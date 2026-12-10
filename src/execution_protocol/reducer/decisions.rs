use super::*;

pub(crate) fn decide(state: &ExecutionState) -> Result<ProtocolDecision, ProtocolViolation> {
    validate_state(state)?;
    if let Some(result) = &state.terminal {
        return Ok(ProtocolDecision::Finish {
            result: result.clone(),
        });
    }
    if let Some(record) = state
        .budgets
        .model_calls
        .values()
        .find(|record| record.state == ModelCallState::Dispatched)
    {
        return Ok(ProtocolDecision::Wait {
            reason: WaitReason::ProviderReconciliation {
                call_id: record.admission.call_id.clone(),
            },
        });
    }
    if state.repository_profile.is_some() && state.stage() == ProtocolStage::Discovery {
        return decide_phase2_discovery(state);
    }
    if state.planning.is_some() && state.stage() == ProtocolStage::Planning {
        return decide_phase3_planning(state);
    }
    if state.implementation.is_some() && state.stage() == ProtocolStage::Implementation {
        return decide_phase4_implementation(state);
    }
    if state.validation.is_some()
        && matches!(
            state.stage(),
            ProtocolStage::Validation | ProtocolStage::Repair
        )
    {
        return decide_phase6_validation(state);
    }
    if state.finalization_policy.is_some()
        && state.review.is_some()
        && state.stage() == ProtocolStage::Review
    {
        return decide_phase7_review(state);
    }
    if state.finalization_policy.is_some()
        && state.publication.is_some()
        && state.stage() == ProtocolStage::Publication
    {
        return decide_phase7_publication(state);
    }
    if let Some(node) = state.active_node() {
        return Ok(ProtocolDecision::Wait {
            reason: WaitReason::ActiveNode {
                node_id: node.id.clone(),
            },
        });
    }
    if let Some(node_id) = state.node_order.iter().find(|node_id| {
        state.nodes.get(*node_id).is_some_and(|node| {
            node.kind.stage() == state.stage() && node.state == NodeState::Ready
        })
    }) {
        let node = state
            .nodes
            .get(node_id)
            .expect("ready node was selected from the aggregate");
        return Ok(ProtocolDecision::Emit {
            event: GraphEvent::NodeStarted {
                node_id: node_id.clone(),
                attempt: node.attempts_started.saturating_add(1),
            }
            .into(),
        });
    }
    Ok(ProtocolDecision::Wait {
        reason: WaitReason::NoRunnableNode {
            stage: state.stage(),
        },
    })
}

/// Production runner entry point. Compatibility-scaffold aggregates remain
/// available to the side-by-side fixture suite but cannot drive real effects.
pub(crate) fn decide_strict_v1(
    state: &ExecutionState,
) -> Result<ProtocolDecision, ProtocolViolation> {
    state.validate_strict_bootstrap_contract()?;
    validate_state(state)?;
    if state.stage() == ProtocolStage::Profiling {
        let Some(profile) = state.repository_profile.as_ref() else {
            return decide(state);
        };
        let requested_goal = state.requested_discovery_goal.as_ref().ok_or(
            ProtocolViolation::DiscoveryContract {
                code: "strict_v1_discovery_goal_missing",
            },
        )?;
        if state.discovery.is_none() {
            return Ok(ProtocolDecision::Emit {
                event: DiscoveryEvent::GoalRecorded {
                    goal: requested_goal.clone(),
                }
                .into(),
            });
        }
        let profile_proof = strict_repository_profile_proof(profile);
        match state.proofs.get(&profile_proof.id) {
            None => {
                return Ok(ProtocolDecision::Emit {
                    event: EvidenceEvent::ProofRecorded {
                        proof: profile_proof,
                    }
                    .into(),
                });
            }
            Some(recorded) if recorded != &profile_proof => {
                return Err(ProtocolViolation::InvalidProof {
                    proof_id: profile_proof.id,
                    code: "strict_v1_repository_profile_proof_mismatch",
                });
            }
            Some(_) => {}
        }
        return Ok(ProtocolDecision::Emit {
            event: LifecycleEvent::PositionAdvanced {
                from: ProtocolStage::Profiling,
                to: ProtocolStage::Discovery,
                proof_id: profile_proof.id,
            }
            .into(),
        });
    }
    decide(state)
}

pub(super) fn decide_phase7_review(
    state: &ExecutionState,
) -> Result<ProtocolDecision, ProtocolViolation> {
    let review = state
        .review
        .as_ref()
        .ok_or(ProtocolViolation::ReviewContract {
            code: "review_state_missing",
        })?;
    let policy = state
        .finalization_policy
        .as_ref()
        .ok_or(ProtocolViolation::ReviewContract {
            code: "finalization_policy_missing",
        })?;
    let plan = state
        .planning
        .as_ref()
        .and_then(|planning| planning.accepted_plan.as_ref())
        .ok_or(ProtocolViolation::ReviewContract {
            code: "review_accepted_plan_missing",
        })?;

    if let Some(convergence) = &review.convergence {
        if let Some(node) = state.active_node() {
            return Ok(ProtocolDecision::Emit {
                event: GraphEvent::NodeFailed {
                    node_id: node.id.clone(),
                    failure_revision_id: review_convergence_failure_revision(convergence),
                    terminal: true,
                }
                .into(),
            });
        }
        return Ok(ProtocolDecision::Finish {
            result: state.authoritative_review_terminal_result()?,
        });
    }

    if let Some(reason) = review.effect_failure_convergence_reason()? {
        return Ok(ProtocolDecision::Emit {
            event: ReviewEvent::ConvergenceEvaluated {
                convergence: ReviewConvergenceV1::new(
                    state.repository_revision.clone(),
                    policy.policy_id.clone(),
                    reason,
                )?,
            }
            .into(),
        });
    }

    if let Some(node) = state.active_node() {
        return match node.kind {
            NodeKind::Review => {
                if review.diff_request.is_none() {
                    return Ok(ProtocolDecision::Emit {
                        event: ReviewEvent::DiffManifestRequested {
                            request: DiffManifestRequestV1::new(
                                node.id.clone(),
                                plan,
                                &review.ancestry,
                                policy,
                            )?,
                        }
                        .into(),
                    });
                }
                if review.diff_manifest.is_none() {
                    return Ok(ProtocolDecision::Perform {
                        effect: EffectRequest::Review(ReviewEffectRequest::BuildDiffManifest {
                            request: Box::new(
                                review
                                    .diff_request
                                    .as_ref()
                                    .expect("diff request was checked")
                                    .clone(),
                            ),
                        }),
                    });
                }
                if let Some(prepared) = review.current_action() {
                    return drive_phase7_review_action(state, prepared);
                }
                if review.next_unreviewed_page().is_some() {
                    return prepare_phase7_review_action(state, review, policy, plan, node);
                }
                if review.diff_review.is_none() {
                    let manifest = review
                        .diff_manifest
                        .as_deref()
                        .expect("diff manifest was checked");
                    return Ok(ProtocolDecision::Emit {
                        event: ReviewEvent::DiffReviewRecorded {
                            review: Box::new(DiffReviewV1::aggregate(
                                manifest,
                                &review.page_reviews,
                            )?),
                        }
                        .into(),
                    });
                }
                let diff_review = review.diff_review.as_deref().expect("review was checked");
                if diff_review.disposition != DiffReviewDispositionV1::Accepted {
                    return Ok(ProtocolDecision::Emit {
                        event: ReviewEvent::ConvergenceEvaluated {
                            convergence: ReviewConvergenceV1::new(
                                state.repository_revision.clone(),
                                policy.policy_id.clone(),
                                ReviewConvergenceReasonV1::DiffReviewBlocked {
                                    review_id: diff_review.review_id.clone(),
                                },
                            )?,
                        }
                        .into(),
                    });
                }
                let proof = state.review_completion_proof()?;
                if state.proofs.get(&proof.id) != Some(&proof) {
                    return Ok(ProtocolDecision::Emit {
                        event: EvidenceEvent::ProofRecorded { proof }.into(),
                    });
                }
                Ok(ProtocolDecision::Emit {
                    event: GraphEvent::NodeSucceeded {
                        node_id: node.id.clone(),
                        proof_id: proof.id,
                    }
                    .into(),
                })
            }
            NodeKind::CompletionEvaluation => {
                if review.completion.is_none() {
                    if let Some(prepared) = review.current_action() {
                        return drive_phase7_review_action(state, prepared);
                    }
                    return prepare_phase7_review_action(state, review, policy, plan, node);
                }
                let completion = review
                    .completion
                    .as_deref()
                    .expect("completion was checked");
                if completion.disposition == CompletionDispositionV1::Incomplete {
                    return Ok(ProtocolDecision::Emit {
                        event: ReviewEvent::ConvergenceEvaluated {
                            convergence: ReviewConvergenceV1::new(
                                state.repository_revision.clone(),
                                policy.policy_id.clone(),
                                ReviewConvergenceReasonV1::CompletionIncomplete {
                                    evaluation_id: completion.evaluation_id.clone(),
                                },
                            )?,
                        }
                        .into(),
                    });
                }
                let proof = state.completion_evaluation_proof()?;
                if state.proofs.get(&proof.id) != Some(&proof) {
                    return Ok(ProtocolDecision::Emit {
                        event: EvidenceEvent::ProofRecorded { proof }.into(),
                    });
                }
                Ok(ProtocolDecision::Emit {
                    event: GraphEvent::NodeSucceeded {
                        node_id: node.id.clone(),
                        proof_id: proof.id,
                    }
                    .into(),
                })
            }
            _ => Err(ProtocolViolation::WrongPosition {
                node_id: node.id.clone(),
                position: ProtocolStage::Review,
            }),
        };
    }

    if let Some(node) = [NodeKind::Review, NodeKind::CompletionEvaluation]
        .into_iter()
        .flat_map(|kind| state.required_nodes(kind))
        .find(|node| node.state == NodeState::Ready)
    {
        return Ok(ProtocolDecision::Emit {
            event: GraphEvent::NodeStarted {
                node_id: node.id.clone(),
                attempt: node.attempts_started.saturating_add(1),
            }
            .into(),
        });
    }

    if state
        .required_nodes(NodeKind::Review)
        .into_iter()
        .chain(state.required_nodes(NodeKind::CompletionEvaluation))
        .any(|node| !matches!(node.state, NodeState::Succeeded { .. }))
    {
        return Ok(ProtocolDecision::Wait {
            reason: WaitReason::NoRunnableNode {
                stage: ProtocolStage::Review,
            },
        });
    }

    let completion = review
        .completion
        .as_deref()
        .ok_or(ProtocolViolation::ReviewContract {
            code: "review_completion_missing",
        })?;
    if review.authority_request.is_none() {
        return Ok(ProtocolDecision::Emit {
            event: ReviewEvent::PublicationAuthorityRequested {
                request: PublicationAuthorityRequestV1::new(policy, completion)?,
            }
            .into(),
        });
    }
    if review.authority.is_none() {
        return Ok(ProtocolDecision::Perform {
            effect: EffectRequest::Review(ReviewEffectRequest::ObservePublicationAuthority {
                request: Box::new(
                    review
                        .authority_request
                        .as_ref()
                        .expect("authority request was checked")
                        .clone(),
                ),
            }),
        });
    }
    if review.eligibility.is_none() {
        let manifest =
            review
                .diff_manifest
                .as_deref()
                .ok_or(ProtocolViolation::ReviewContract {
                    code: "review_diff_manifest_missing",
                })?;
        let diff_review =
            review
                .diff_review
                .as_deref()
                .ok_or(ProtocolViolation::ReviewContract {
                    code: "review_diff_review_missing",
                })?;
        let authority = review.authority.as_ref().expect("authority was checked");
        let review_proof = state.review_completion_proof()?;
        let completion_proof = state.completion_evaluation_proof()?;
        let facts = state.publication_eligibility_facts(&review.ancestry)?;
        return Ok(ProtocolDecision::Emit {
            event: ReviewEvent::PublicationEligibilityEvaluated {
                eligibility: Box::new(PublicationEligibilityRecord::new(
                    policy,
                    &review.ancestry,
                    manifest,
                    diff_review,
                    review_proof.id,
                    completion,
                    completion_proof.id,
                    authority,
                    facts,
                )?),
            }
            .into(),
        });
    }
    let eligibility = review
        .eligibility
        .as_deref()
        .expect("eligibility was checked");
    if !eligibility.is_granted() {
        return Ok(ProtocolDecision::Emit {
            event: ReviewEvent::ConvergenceEvaluated {
                convergence: ReviewConvergenceV1::new(
                    state.repository_revision.clone(),
                    policy.policy_id.clone(),
                    ReviewConvergenceReasonV1::PublicationEligibilityDenied {
                        eligibility_id: eligibility.eligibility_id.clone(),
                    },
                )?,
            }
            .into(),
        });
    }
    let proof = state.publication_eligibility_proof()?;
    if state.proofs.get(&proof.id) != Some(&proof) {
        return Ok(ProtocolDecision::Emit {
            event: EvidenceEvent::ProofRecorded { proof }.into(),
        });
    }
    Ok(ProtocolDecision::Emit {
        event: LifecycleEvent::PositionAdvanced {
            from: ProtocolStage::Review,
            to: ProtocolStage::Publication,
            proof_id: proof.id,
        }
        .into(),
    })
}

pub(super) fn drive_phase7_review_action(
    state: &ExecutionState,
    prepared: &PreparedReviewActionV1,
) -> Result<ProtocolDecision, ProtocolViolation> {
    Ok(
        match state
            .budgets
            .model_calls
            .get(&prepared.admission.call_id)
            .map(|record| &record.state)
        {
            None => ProtocolDecision::Emit {
                event: BudgetEvent::ModelCallAdmitted {
                    admission: prepared.admission.clone(),
                }
                .into(),
            },
            Some(ModelCallState::Admitted) => ProtocolDecision::Emit {
                event: BudgetEvent::ModelCallReserved {
                    call_id: prepared.admission.call_id.clone(),
                }
                .into(),
            },
            Some(ModelCallState::Reserved) => ProtocolDecision::Perform {
                effect: EffectRequest::Review(ReviewEffectRequest::DispatchProvider {
                    envelope: Box::new(prepared.envelope.clone()),
                }),
            },
            Some(ModelCallState::Dispatched) => ProtocolDecision::Wait {
                reason: WaitReason::ProviderReconciliation {
                    call_id: prepared.admission.call_id.clone(),
                },
            },
            Some(ModelCallState::ReconciledConsumed { .. }) => ProtocolDecision::Wait {
                reason: WaitReason::ReviewObservation {
                    action_id: prepared.envelope.action_id.clone(),
                },
            },
            Some(ModelCallState::ReconciledReleased) => ProtocolDecision::Emit {
                event: ReviewEvent::ActionReleased {
                    action_id: prepared.envelope.action_id.clone(),
                }
                .into(),
            },
        },
    )
}

pub(super) fn decide_phase7_publication(
    state: &ExecutionState,
) -> Result<ProtocolDecision, ProtocolViolation> {
    let policy =
        state
            .finalization_policy
            .as_ref()
            .ok_or(ProtocolViolation::PublicationContract {
                code: "finalization_policy_missing",
            })?;
    let review = state
        .review
        .as_ref()
        .ok_or(ProtocolViolation::PublicationContract {
            code: "review_state_missing",
        })?;
    let eligibility =
        review
            .eligibility
            .as_deref()
            .ok_or(ProtocolViolation::PublicationContract {
                code: "publication_eligibility_missing",
            })?;
    let publication = state
        .publication
        .as_ref()
        .ok_or(ProtocolViolation::PublicationContract {
            code: "publication_state_missing",
        })?;

    if let Some(convergence) = &publication.convergence {
        if let Some(node) = state.active_node() {
            return Ok(ProtocolDecision::Emit {
                event: GraphEvent::NodeFailed {
                    node_id: node.id.clone(),
                    failure_revision_id: publication_convergence_failure_revision(convergence),
                    terminal: true,
                }
                .into(),
            });
        }
        return Ok(ProtocolDecision::Finish {
            result: state.authoritative_publication_terminal_result()?,
        });
    }

    if let Some(node) = state.active_node() {
        if node.kind != NodeKind::Publication || node.id != publication.publication_node_id {
            return Err(ProtocolViolation::WrongPosition {
                node_id: node.id.clone(),
                position: ProtocolStage::Publication,
            });
        }
        if publication.completion.is_some() {
            let proof = state.publication_completion_proof()?;
            if state.proofs.get(&proof.id) != Some(&proof) {
                return Ok(ProtocolDecision::Emit {
                    event: EvidenceEvent::ProofRecorded { proof }.into(),
                });
            }
            return Ok(ProtocolDecision::Emit {
                event: GraphEvent::NodeSucceeded {
                    node_id: node.id.clone(),
                    proof_id: proof.id,
                }
                .into(),
            });
        }

        if let Some(last) = publication.attempts.last()
            && last.observation.is_none()
        {
            let material = matches!(last.intent, PublicationAttemptIntentV1::PullRequest(_))
                .then(|| publication_pull_request_material(publication))
                .transpose()?;
            let effect = publication.pending_effect(material)?.ok_or(
                ProtocolViolation::PublicationContract {
                    code: "publication_open_intent_has_no_effect",
                },
            )?;
            return Ok(ProtocolDecision::Perform {
                effect: EffectRequest::Publication(effect),
            });
        }

        if let Some(convergence) = publication.build_convergence(&policy.publication)? {
            return Ok(ProtocolDecision::Emit {
                event: PublicationEvent::ConvergenceEvaluated { convergence }.into(),
            });
        }

        let next_operation = match publication.attempts.last() {
            None => Some(PublicationOperationV1::Commit),
            Some(last) => match last.observation.as_ref() {
                Some(PublicationAttemptObservationV1::Commit(observation)) => {
                    match &observation.outcome {
                        CommitOutcomeV1::Confirmed { .. } => Some(PublicationOperationV1::Push),
                        CommitOutcomeV1::Failed {
                            failure: PublicationEffectFailureV1::Retryable { .. },
                        } => Some(PublicationOperationV1::Commit),
                        CommitOutcomeV1::Failed { .. } => None,
                    }
                }
                Some(PublicationAttemptObservationV1::Push(observation)) => {
                    match &observation.outcome {
                        ExactLeasePushOutcomeV1::Confirmed { .. } => {
                            Some(PublicationOperationV1::PullRequest)
                        }
                        ExactLeasePushOutcomeV1::Failed {
                            failure: PublicationEffectFailureV1::Retryable { .. },
                        } => Some(PublicationOperationV1::Push),
                        ExactLeasePushOutcomeV1::RemoteBranchMoved { .. }
                        | ExactLeasePushOutcomeV1::Failed { .. } => None,
                    }
                }
                Some(PublicationAttemptObservationV1::PullRequest(observation)) => {
                    match &observation.outcome {
                        PullRequestOutcomeV1::Confirmed { .. } => None,
                        PullRequestOutcomeV1::Failed {
                            failure: PublicationEffectFailureV1::Retryable { .. },
                        } => Some(PublicationOperationV1::PullRequest),
                        PullRequestOutcomeV1::Failed { .. } => None,
                    }
                }
                None => None,
            },
        };

        if let Some(operation) = next_operation {
            let event = match operation {
                PublicationOperationV1::Commit => {
                    let manifest = review.diff_manifest.as_deref().ok_or(
                        ProtocolViolation::PublicationContract {
                            code: "publication_diff_manifest_missing",
                        },
                    )?;
                    let authority = review.authority.as_ref().ok_or(
                        ProtocolViolation::PublicationContract {
                            code: "publication_authority_missing",
                        },
                    )?;
                    let tree = CommitTreeBindingV1::from_review_authority(
                        eligibility,
                        manifest,
                        authority,
                    )?;
                    PublicationEvent::CommitIntentPersisted {
                        intent: publication.prepare_commit_intent(
                            &policy.publication,
                            eligibility,
                            tree,
                        )?,
                    }
                }
                PublicationOperationV1::Push => PublicationEvent::PushIntentPersisted {
                    intent: publication.prepare_push_intent(&policy.publication, eligibility)?,
                },
                PublicationOperationV1::PullRequest => {
                    let material = publication_pull_request_material(publication)?;
                    PublicationEvent::PullRequestIntentPersisted {
                        intent: publication.prepare_pull_request_intent(
                            &policy.publication,
                            eligibility,
                            &material,
                        )?,
                    }
                }
            };
            return Ok(ProtocolDecision::Emit {
                event: event.into(),
            });
        }

        if publication.attempts.last().is_some_and(|last| {
            matches!(
                last.observation,
                Some(PublicationAttemptObservationV1::PullRequest(
                    PullRequestObservationV1 {
                        outcome: PullRequestOutcomeV1::Confirmed { .. },
                        ..
                    }
                ))
            )
        }) {
            return Ok(ProtocolDecision::Emit {
                event: PublicationEvent::CompletionRecorded {
                    completion: publication.build_completion(&policy.publication)?,
                }
                .into(),
            });
        }

        return Err(ProtocolViolation::PublicationContract {
            code: "publication_has_no_authoritative_next_step",
        });
    }

    if let Some(node) = state
        .required_nodes(NodeKind::Publication)
        .into_iter()
        .find(|node| node.state == NodeState::Ready)
    {
        return Ok(ProtocolDecision::Emit {
            event: GraphEvent::NodeStarted {
                node_id: node.id.clone(),
                attempt: node.attempts_started.saturating_add(1),
            }
            .into(),
        });
    }

    if publication.completion.is_some()
        && state
            .required_nodes(NodeKind::Publication)
            .iter()
            .all(|node| matches!(node.state, NodeState::Succeeded { .. }))
    {
        return Ok(ProtocolDecision::Finish {
            result: state.authoritative_publication_terminal_result()?,
        });
    }

    Ok(ProtocolDecision::Wait {
        reason: WaitReason::NoRunnableNode {
            stage: ProtocolStage::Publication,
        },
    })
}

pub(super) fn publication_pull_request_material(
    publication: &PublicationStateV1,
) -> Result<RawPullRequestMaterialV1, ProtocolViolation> {
    let marker = publication.pull_request_execution_marker_hash();
    RawPullRequestMaterialV1::new(
        format!("RustGrid execution {}", publication.execution_id.as_str()).into_bytes(),
        format!(
            "RustGrid publication reconciliation\nexecution_marker={marker}\neligibility={}",
            publication.eligibility_id.as_str()
        )
        .into_bytes(),
    )
    .map_err(Into::into)
}

pub(super) fn prepare_phase7_review_action(
    state: &ExecutionState,
    review: &ReviewStateV1,
    policy: &FinalizationPolicyV1,
    plan: &AcceptedPlan,
    node: &ExecutionNode,
) -> Result<ProtocolDecision, ProtocolViolation> {
    let remaining = state.planning_budget_remaining(&node.id)?;
    let binding = match node.kind {
        NodeKind::Review => {
            let manifest =
                review
                    .diff_manifest
                    .as_deref()
                    .ok_or(ProtocolViolation::ReviewContract {
                        code: "review_diff_manifest_missing",
                    })?;
            let page = review
                .next_unreviewed_page()
                .ok_or(ProtocolViolation::ReviewContract {
                    code: "review_page_missing",
                })?;
            ReviewContextBindingV1::DiffPage {
                manifest_id: manifest.manifest_id.clone(),
                diff_hash: manifest.diff_hash.clone(),
                page_id: page.page_id.clone(),
                page_index: page.index,
                page_content_hash: page.content_hash.clone(),
                content_address: page.content_address.clone(),
                artifact_locator_hash: page.artifact_locator_hash.clone(),
                persistence_receipt_hash: page.persistence_receipt_hash.clone(),
                page_byte_len: page.byte_len,
            }
        }
        NodeKind::CompletionEvaluation => {
            let manifest =
                review
                    .diff_manifest
                    .as_deref()
                    .ok_or(ProtocolViolation::ReviewContract {
                        code: "completion_diff_manifest_missing",
                    })?;
            let diff_review =
                review
                    .diff_review
                    .as_deref()
                    .ok_or(ProtocolViolation::ReviewContract {
                        code: "completion_diff_review_missing",
                    })?;
            ReviewContextBindingV1::Completion {
                manifest_id: manifest.manifest_id.clone(),
                diff_hash: manifest.diff_hash.clone(),
                diff_review_id: diff_review.review_id.clone(),
                page_review_ids: diff_review.ordered_page_review_ids.clone(),
            }
        }
        _ => {
            return Err(ProtocolViolation::WrongPosition {
                node_id: node.id.clone(),
                position: ProtocolStage::Review,
            });
        }
    };
    if remaining.is_exhausted() {
        let rejected_current_binding = review.rejected_actions.keys().any(|action_id| {
            review.actions.get(action_id).is_some_and(|prepared| {
                prepared.context.node_id == node.id && prepared.context.binding == binding
            })
        });
        let reason = if rejected_current_binding {
            ReviewConvergenceReasonV1::ProviderProtocolExhausted {
                node_id: node.id.clone(),
            }
        } else if node.kind == NodeKind::Review {
            ReviewConvergenceReasonV1::ReviewBudgetExhausted {
                node_id: node.id.clone(),
            }
        } else {
            ReviewConvergenceReasonV1::CompletionBudgetExhausted {
                node_id: node.id.clone(),
            }
        };
        return Ok(ProtocolDecision::Emit {
            event: ReviewEvent::ConvergenceEvaluated {
                convergence: ReviewConvergenceV1::new(
                    state.repository_revision.clone(),
                    policy.policy_id.clone(),
                    reason,
                )?,
            }
            .into(),
        });
    }
    if let Some(reason) =
        review.uncontacted_release_convergence(&binding, node.id.clone(), policy)?
    {
        return Ok(ProtocolDecision::Emit {
            event: ReviewEvent::ConvergenceEvaluated {
                convergence: ReviewConvergenceV1::new(
                    state.repository_revision.clone(),
                    policy.policy_id.clone(),
                    reason,
                )?,
            }
            .into(),
        });
    }
    let prior = review
        .actions
        .values()
        .filter(|prepared| prepared.context.binding == binding)
        .max_by_key(|prepared| prepared.envelope.retry_index);
    let (retry_index, prior_action_id) = prior.map_or((1, None), |prepared| {
        (
            prepared.envelope.retry_index.saturating_add(1),
            Some(prepared.envelope.action_id.clone()),
        )
    });
    let criterion_ids = review.criterion_ids.clone();
    let mut evidence_ids = state
        .validation
        .as_ref()
        .into_iter()
        .flat_map(|validation| validation.current_evidence_by_gate.values())
        .map(|evidence_id| EvidenceId::new(evidence_id.as_str()))
        .collect::<BTreeSet<_>>();
    evidence_ids.insert(policy.policy_evidence_id.clone());
    let manifest = review
        .diff_manifest
        .as_deref()
        .ok_or(ProtocolViolation::ReviewContract {
            code: "review_diff_manifest_missing",
        })?;
    let estimated_input_tokens = conservative_review_input_tokens(
        plan,
        &review.ancestry,
        manifest,
        review.diff_review.as_deref(),
        &binding,
        &criterion_ids,
        &evidence_ids,
    )?;
    if estimated_input_tokens > node.budget.max_input_tokens_per_call {
        return Ok(ProtocolDecision::Emit {
            event: ReviewEvent::ConvergenceEvaluated {
                convergence: ReviewConvergenceV1::new(
                    state.repository_revision.clone(),
                    policy.policy_id.clone(),
                    if node.kind == NodeKind::Review {
                        ReviewConvergenceReasonV1::ReviewBudgetExhausted {
                            node_id: node.id.clone(),
                        }
                    } else {
                        ReviewConvergenceReasonV1::CompletionBudgetExhausted {
                            node_id: node.id.clone(),
                        }
                    },
                )?,
            }
            .into(),
        });
    }
    let materialized_context_hash = stable_sha256(&[
        "execution-protocol-v1:review-materialized-context",
        &hex::encode(
            serde_json::to_vec(&(
                &review.ancestry.ancestry_hash,
                &binding,
                &criterion_ids,
                &evidence_ids,
                estimated_input_tokens,
            ))
            .map_err(|error| ProtocolViolation::EventSerialization {
                detail: error.to_string(),
            })?,
        ),
    ]);
    let prepared = PreparedReviewActionV1::new(
        &state.execution_id,
        state.execution_attempt,
        node.id.clone(),
        node.attempts_started,
        retry_index,
        prior_action_id,
        state.repository_revision.clone(),
        plan.plan_id.clone(),
        plan.plan_revision_id.clone(),
        policy.policy_id.clone(),
        &review.ancestry,
        binding,
        criterion_ids,
        evidence_ids,
        node.budget.max_input_tokens_per_call,
        estimated_input_tokens,
        node.budget.max_output_tokens_per_call,
        remaining.cost_micros,
        remaining.duration_ms,
        materialized_context_hash,
    )?;
    Ok(ProtocolDecision::Emit {
        event: ReviewEvent::ActionPrepared {
            prepared: Box::new(prepared),
        }
        .into(),
    })
}

pub(super) fn decide_phase4_implementation(
    state: &ExecutionState,
) -> Result<ProtocolDecision, ProtocolViolation> {
    let implementation =
        state
            .implementation
            .as_ref()
            .ok_or(ProtocolViolation::ImplementationContract {
                code: "implementation_state_missing",
            })?;
    let planning = state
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

    if let Some(node) = state.active_node() {
        if node.kind != NodeKind::Implementation {
            return Err(ProtocolViolation::WrongPosition {
                node_id: node.id.clone(),
                position: ProtocolStage::Implementation,
            });
        }
        if matches!(node.state, NodeState::Waiting { .. }) {
            return Ok(ProtocolDecision::Wait {
                reason: WaitReason::ActiveNode {
                    node_id: node.id.clone(),
                },
            });
        }
        if let Some(prepared) = implementation.prepared_context_for_node(&node.id) {
            if let Some(decision) = decide_phase5_mutation(state, node, prepared)? {
                return Ok(decision);
            }
            if prepared.manifest.repository_revision != state.repository_revision {
                return Ok(ProtocolDecision::Emit {
                    event: ImplementationEvent::TargetContextSuperseded {
                        supersession: Box::new(TargetContextSupersession::new(
                            prepared,
                            state.repository_revision.clone(),
                        )?),
                    }
                    .into(),
                });
            }
            return Ok(ProtocolDecision::Wait {
                reason: WaitReason::ImplementationContextReady {
                    node_id: node.id.clone(),
                    context_manifest_id: prepared.context_manifest_id.clone(),
                },
            });
        }
        let discovery =
            state
                .discovery
                .as_ref()
                .ok_or(ProtocolViolation::ImplementationContract {
                    code: "implementation_discovery_state_missing",
                })?;
        let request = build_target_context_load_request(
            &state.execution_id,
            state.execution_attempt,
            &state.repository_revision,
            node,
            plan,
            discovery,
        )?;
        return Ok(ProtocolDecision::Perform {
            effect: EffectRequest::Implementation(ImplementationEffectRequest::LoadTargetContext {
                request: Box::new(request),
            }),
        });
    }

    if let Some(result) = state.authoritative_mutation_terminal_result()? {
        return Ok(ProtocolDecision::Finish { result });
    }

    if let Some(node) = state.node_order.iter().find_map(|node_id| {
        state
            .nodes
            .get(node_id)
            .filter(|node| node.kind == NodeKind::Implementation && node.state == NodeState::Ready)
    }) {
        return Ok(ProtocolDecision::Emit {
            event: GraphEvent::NodeStarted {
                node_id: node.id.clone(),
                attempt: node.attempts_started.saturating_add(1),
            }
            .into(),
        });
    }

    let required_implementation = state.required_nodes(NodeKind::Implementation);
    if !required_implementation.is_empty()
        && required_implementation
            .iter()
            .all(|node| matches!(node.state, NodeState::Succeeded { .. }))
    {
        let barrier = state.implementation_barrier_proof()?;
        if state.proofs.get(&barrier.id) != Some(&barrier) {
            return Ok(ProtocolDecision::Emit {
                event: EvidenceEvent::ProofRecorded { proof: barrier }.into(),
            });
        }
        return Ok(ProtocolDecision::Emit {
            event: LifecycleEvent::PositionAdvanced {
                from: ProtocolStage::Implementation,
                to: ProtocolStage::Validation,
                proof_id: barrier.id,
            }
            .into(),
        });
    }

    Ok(ProtocolDecision::Wait {
        reason: WaitReason::NoRunnableNode {
            stage: ProtocolStage::Implementation,
        },
    })
}

pub(super) fn decide_phase6_validation(
    state: &ExecutionState,
) -> Result<ProtocolDecision, ProtocolViolation> {
    let validation = state
        .validation
        .as_ref()
        .ok_or(ProtocolViolation::ValidationContract {
            code: "validation_state_missing",
        })?;
    let policy = state
        .validation_policy
        .as_ref()
        .ok_or(ProtocolViolation::ValidationContract {
            code: "validation_policy_missing",
        })?;

    if state.stage() == ProtocolStage::Repair
        && let Some(result) = state.authoritative_repair_mutation_terminal_result()?
    {
        return Ok(ProtocolDecision::Finish { result });
    }

    if let Some(convergence) = &validation.convergence {
        if let Some(node) = state.active_node() {
            return Ok(ProtocolDecision::Emit {
                event: GraphEvent::NodeFailed {
                    node_id: node.id.clone(),
                    failure_revision_id: convergence.failure_revision_id.clone(),
                    terminal: true,
                }
                .into(),
            });
        }
        return Ok(ProtocolDecision::Finish {
            result: state.authoritative_validation_terminal_result()?,
        });
    }

    match state.stage() {
        ProtocolStage::Validation => decide_phase6_gate(state, validation, policy),
        ProtocolStage::Repair => decide_phase6_repair(state, validation, policy),
        stage => Err(ProtocolViolation::IllegalTransition {
            from: stage,
            to: ProtocolStage::Validation,
        }),
    }
}

pub(super) fn decide_phase6_gate(
    state: &ExecutionState,
    validation: &ValidationState,
    policy: &ValidationPolicyV1,
) -> Result<ProtocolDecision, ProtocolViolation> {
    if let Some(failure) = validation.current_failure() {
        let node =
            state
                .nodes
                .get(&failure.node_id)
                .ok_or_else(|| ProtocolViolation::UnknownNode {
                    node_id: failure.node_id.clone(),
                })?;
        match &node.state {
            NodeState::Active { .. } => {
                return Ok(ProtocolDecision::Emit {
                    event: GraphEvent::NodeFailed {
                        node_id: node.id.clone(),
                        failure_revision_id: failure.failure_revision_id.clone(),
                        terminal: false,
                    }
                    .into(),
                });
            }
            NodeState::FailedRecoverable {
                failure_revision_id,
            } if failure_revision_id == &failure.failure_revision_id => {
                let proof = state.validation_failure_proof(failure)?;
                if state.proofs.get(&proof.id) != Some(&proof) {
                    return Ok(ProtocolDecision::Emit {
                        event: EvidenceEvent::ProofRecorded { proof }.into(),
                    });
                }
                return Ok(ProtocolDecision::Emit {
                    event: LifecycleEvent::PositionAdvanced {
                        from: ProtocolStage::Validation,
                        to: ProtocolStage::Repair,
                        proof_id: proof.id,
                    }
                    .into(),
                });
            }
            _ => {
                return Err(ProtocolViolation::ValidationContract {
                    code: "validation_failure_node_state_mismatch",
                });
            }
        }
    }

    if let Some(node) = state.active_node() {
        if node.kind != NodeKind::Validation {
            return Err(ProtocolViolation::WrongPosition {
                node_id: node.id.clone(),
                position: ProtocolStage::Validation,
            });
        }
        let failed_evidence = validation
            .node_gates
            .get(&node.id)
            .into_iter()
            .flatten()
            .filter_map(|gate_id| validation.run_for_gate(gate_id))
            .filter_map(|run| run.evidence.as_ref())
            .find(|evidence| {
                matches!(
                    evidence.outcome,
                    ValidationEvidenceOutcome::DomainFailed { .. }
                )
            });
        if let Some(evidence) = failed_evidence {
            let failure = ValidationFailureRevisionV1::from_evidence(evidence)?;
            return Ok(ProtocolDecision::Emit {
                event: ValidationEvent::ValidationFailureRevisionRecorded { failure }.into(),
            });
        }

        let next_gate = validation.next_gate();
        if next_gate.is_none_or(|gate| gate.node_id != node.id) {
            let proof = state.validation_pass_proof(&node.id)?;
            if state.proofs.get(&proof.id) != Some(&proof) {
                return Ok(ProtocolDecision::Emit {
                    event: EvidenceEvent::ProofRecorded { proof }.into(),
                });
            }
            return Ok(ProtocolDecision::Emit {
                event: GraphEvent::NodeSucceeded {
                    node_id: node.id.clone(),
                    proof_id: proof.id,
                }
                .into(),
            });
        }
        let gate = next_gate.expect("active validation gate was checked");
        let Some(run) = validation.run_for_gate(&gate.gate_id) else {
            let run_attempt = validation
                .runs
                .values()
                .filter(|run| run.request.schedule.gate_id == gate.gate_id)
                .count()
                .saturating_add(1) as u32;
            if run_attempt > gate.max_runs {
                let failure_revision_id = FailureRevisionId::new(format!(
                    "epv1:{}",
                    stable_sha256(&[
                        "execution-protocol-v1:validation-run-budget-exhausted",
                        gate.gate_id.as_str(),
                        state.repository_revision.as_str(),
                        &gate.max_runs.to_string(),
                    ])
                ));
                let convergence = ValidationConvergence::new(
                    failure_revision_id,
                    state.repository_revision.clone(),
                    ValidationConvergenceReason::GateRunBudgetExhausted {
                        gate_id: gate.gate_id.clone(),
                    },
                )?;
                return Ok(ProtocolDecision::Emit {
                    event: ValidationEvent::ConvergenceEvaluated { convergence }.into(),
                });
            }
            let kind =
                validation
                    .pending_rerun
                    .as_ref()
                    .map_or(ValidationRunKind::Initial, |rerun| {
                        ValidationRunKind::ExactRepairRerun {
                            failure_revision_id: rerun.failure_revision_id.clone(),
                            repair_intent_id: rerun.repair_intent_id.clone(),
                            verified_repair_evidence_id: rerun.verified_repair_evidence_id.clone(),
                        }
                    });
            let schedule = ValidationRunSchedule::new(
                state.execution_id.clone(),
                state.execution_attempt,
                gate,
                node.attempts_started,
                state.repository_revision.clone(),
                run_attempt,
                kind,
            )?;
            let request = ValidationProcessRequest::new(schedule, gate, policy)?;
            return Ok(ProtocolDecision::Emit {
                event: ValidationEvent::ValidationScheduled { request }.into(),
            });
        };
        if run.started.is_none() && run.completed.is_none() {
            return Ok(ProtocolDecision::Perform {
                effect: EffectRequest::Validation(ValidationEffectRequest::RunProcess {
                    request: Box::new(run.request.clone()),
                }),
            });
        }
        if run.completed.is_none() {
            return Ok(ProtocolDecision::Wait {
                reason: WaitReason::ValidationProcessObservation {
                    run_id: run.request.schedule.run_id.clone(),
                    process_id: run
                        .started
                        .as_ref()
                        .map(|started| started.process_id.clone()),
                },
            });
        }
        let completed = run.completed.as_ref().expect("completion was checked");
        if let ValidationProcessResult::InfrastructureFailure { kind, .. } = completed.result {
            let failure_revision_id = FailureRevisionId::new(format!(
                "epv1:{}",
                stable_sha256(&[
                    "execution-protocol-v1:validation-infrastructure-failure",
                    run.request.schedule.run_id.as_str(),
                    &completed.completion_hash,
                ])
            ));
            let convergence = ValidationConvergence::new(
                failure_revision_id,
                state.repository_revision.clone(),
                ValidationConvergenceReason::InfrastructureFailure {
                    kind,
                    run_id: run.request.schedule.run_id.clone(),
                },
            )?;
            return Ok(ProtocolDecision::Emit {
                event: ValidationEvent::ConvergenceEvaluated { convergence }.into(),
            });
        }
        return Ok(ProtocolDecision::Wait {
            reason: WaitReason::ValidationProcessObservation {
                run_id: run.request.schedule.run_id.clone(),
                process_id: run
                    .started
                    .as_ref()
                    .map(|started| started.process_id.clone()),
            },
        });
    }

    if let Some(gate) = validation.next_gate() {
        let node =
            state
                .nodes
                .get(&gate.node_id)
                .ok_or_else(|| ProtocolViolation::UnknownNode {
                    node_id: gate.node_id.clone(),
                })?;
        if node.state != NodeState::Ready {
            return Err(ProtocolViolation::ValidationContract {
                code: "canonical_validation_gate_not_ready",
            });
        }
        return Ok(ProtocolDecision::Emit {
            event: GraphEvent::NodeStarted {
                node_id: node.id.clone(),
                attempt: node.attempts_started.saturating_add(1),
            }
            .into(),
        });
    }

    let proof = state.required_validation_proof()?;
    if state.proofs.get(&proof.id) != Some(&proof) {
        return Ok(ProtocolDecision::Emit {
            event: EvidenceEvent::ProofRecorded { proof }.into(),
        });
    }
    Ok(ProtocolDecision::Emit {
        event: LifecycleEvent::PositionAdvanced {
            from: ProtocolStage::Validation,
            to: ProtocolStage::Review,
            proof_id: proof.id,
        }
        .into(),
    })
}

pub(super) fn decide_phase6_repair(
    state: &ExecutionState,
    validation: &ValidationState,
    policy: &ValidationPolicyV1,
) -> Result<ProtocolDecision, ProtocolViolation> {
    if let Some(rerun) = &validation.pending_rerun {
        let proof = state.validation_rerun_proof(rerun)?;
        if state.proofs.get(&proof.id) != Some(&proof) {
            return Ok(ProtocolDecision::Emit {
                event: EvidenceEvent::ProofRecorded { proof }.into(),
            });
        }
        return Ok(ProtocolDecision::Emit {
            event: LifecycleEvent::PositionAdvanced {
                from: ProtocolStage::Repair,
                to: ProtocolStage::Validation,
                proof_id: proof.id,
            }
            .into(),
        });
    }
    let failure = validation
        .current_failure()
        .ok_or(ProtocolViolation::ValidationContract {
            code: "repair_without_active_validation_failure",
        })?;
    let evidence = validation
        .evidence
        .get(&failure.validation_evidence_id)
        .ok_or(ProtocolViolation::ValidationContract {
            code: "repair_failure_evidence_missing",
        })?;
    let plan = state
        .planning
        .as_ref()
        .and_then(|planning| planning.accepted_plan.as_ref())
        .ok_or(ProtocolViolation::ValidationContract {
            code: "repair_accepted_plan_missing",
        })?;
    let profile =
        state
            .repository_profile
            .as_ref()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "repair_repository_profile_missing",
            })?;
    let gate =
        validation
            .gates
            .get(&failure.gate_id)
            .ok_or(ProtocolViolation::ValidationContract {
                code: "repair_originating_gate_missing",
            })?;
    if let Some(exhausted_gate) = validation_repair_rerun_budget_exhausted_gate(validation) {
        let convergence =
            validation_gate_run_budget_convergence(exhausted_gate, &state.repository_revision)?;
        return Ok(ProtocolDecision::Emit {
            event: ValidationEvent::ConvergenceEvaluated { convergence }.into(),
        });
    }

    let ranking = if let Some(ranking) = validation.rankings.get(&failure.failure_revision_id) {
        ranking
    } else {
        let relationships = state
            .discovery
            .as_ref()
            .map(|discovery| &discovery.relationships)
            .ok_or(ProtocolViolation::ValidationContract {
                code: "repair_discovery_evidence_missing",
            })?;
        let ranking = rank_repair_candidates(failure, evidence, plan, relationships)?;
        return Ok(ProtocolDecision::Emit {
            event: ValidationEvent::RepairCandidatesRanked { ranking }.into(),
        });
    };
    let baselines = state.repair_mutation_baselines(failure);
    let evaluation =
        if let Some(evaluation) = validation.eligibility.get(&failure.failure_revision_id) {
            evaluation
        } else {
            let evaluation = evaluate_repair_eligibility(
                ranking, failure, evidence, plan, profile, policy, &baselines,
            )?;
            return Ok(ProtocolDecision::Emit {
                event: ValidationEvent::RepairEligibilityEvaluated { evaluation }.into(),
            });
        };
    let selection = if let Some(selection) = validation.selections.get(&failure.failure_revision_id)
    {
        selection
    } else {
        let Some(selection) =
            select_repair_target(ranking, evaluation, failure, gate, plan, policy, &baselines)?
        else {
            let convergence = ValidationConvergence::new(
                failure.failure_revision_id.clone(),
                state.repository_revision.clone(),
                ValidationConvergenceReason::NoValidRepair,
            )?;
            return Ok(ProtocolDecision::Emit {
                event: ValidationEvent::ConvergenceEvaluated { convergence }.into(),
            });
        };
        return Ok(ProtocolDecision::Emit {
            event: ValidationEvent::RepairTargetSelected { selection }.into(),
        });
    };

    let eligibility_proof = state.repair_eligibility_proof(selection)?;
    if state.proofs.get(&eligibility_proof.id) != Some(&eligibility_proof) {
        return Ok(ProtocolDecision::Emit {
            event: EvidenceEvent::ProofRecorded {
                proof: eligibility_proof,
            }
            .into(),
        });
    }
    if !state.nodes.contains_key(&selection.repair_node.id) {
        return Ok(ProtocolDecision::Emit {
            event: GraphEvent::ValidationRepairNodeAdded {
                eligibility_proof_id: eligibility_proof.id,
                node: selection.repair_node.clone(),
            }
            .into(),
        });
    }
    if let Some(node) = state.active_node() {
        if node.kind != NodeKind::ValidationRepair || node.id != selection.repair_node.id {
            return Err(ProtocolViolation::ValidationContract {
                code: "repair_active_owner_mismatch",
            });
        }
        if matches!(node.state, NodeState::Waiting { .. }) {
            return Ok(ProtocolDecision::Wait {
                reason: WaitReason::ActiveNode {
                    node_id: node.id.clone(),
                },
            });
        }
        if let Some(prepared) = validation
            .repair_contexts
            .prepared_context_for_node(&node.id)
        {
            if let Some(decision) = decide_phase5_mutation(state, node, prepared)? {
                return Ok(decision);
            }
            return Ok(ProtocolDecision::Wait {
                reason: WaitReason::ImplementationContextReady {
                    node_id: node.id.clone(),
                    context_manifest_id: prepared.context_manifest_id.clone(),
                },
            });
        }
        let baseline = baselines.get(&selection.intent.target_id).ok_or(
            ProtocolViolation::ValidationContract {
                code: "repair_target_context_baseline_missing",
            },
        )?;
        let discovery = state
            .discovery
            .as_ref()
            .ok_or(ProtocolViolation::ValidationContract {
                code: "repair_target_context_discovery_missing",
            })?;
        let request = build_validation_repair_target_context_load_request(
            &state.execution_id,
            state.execution_attempt,
            &state.repository_revision,
            node,
            selection,
            failure,
            baseline,
            plan,
            discovery,
        )?;
        return Ok(ProtocolDecision::Perform {
            effect: EffectRequest::Validation(ValidationEffectRequest::LoadRepairTargetContext {
                request: Box::new(request),
            }),
        });
    }
    let node = state.nodes.get(&selection.repair_node.id).ok_or_else(|| {
        ProtocolViolation::UnknownNode {
            node_id: selection.repair_node.id.clone(),
        }
    })?;
    if let NodeState::Succeeded { proof_id } = &node.state {
        state
            .proofs
            .get(proof_id)
            .ok_or_else(|| ProtocolViolation::UnknownProof {
                proof_id: proof_id.clone(),
            })?;
        if !validation
            .invalidations
            .contains_key(&failure.failure_revision_id)
        {
            let invalidation = state.authoritative_repair_invalidation(failure, selection)?;
            return Ok(ProtocolDecision::Emit {
                event: ValidationEvent::PriorValidationInvalidated { invalidation }.into(),
            });
        }
        if !validation.reruns.contains_key(&failure.failure_revision_id) {
            let invalidation = validation
                .invalidations
                .get(&failure.failure_revision_id)
                .expect("repair invalidation presence was checked");
            return Ok(ProtocolDecision::Emit {
                event: ValidationEvent::ValidationRerunScheduled {
                    rerun: ValidationRerunSchedule::new(invalidation, selection, gate)?,
                }
                .into(),
            });
        }
    }
    if node.state == NodeState::Ready {
        return Ok(ProtocolDecision::Emit {
            event: GraphEvent::NodeStarted {
                node_id: node.id.clone(),
                attempt: node.attempts_started.saturating_add(1),
            }
            .into(),
        });
    }
    Ok(ProtocolDecision::Wait {
        reason: WaitReason::NoRunnableNode {
            stage: ProtocolStage::Repair,
        },
    })
}

pub(super) fn validation_gate_run_budget_convergence(
    gate: &ValidationGateV1,
    repository_revision: &RepositoryRevisionId,
) -> Result<ValidationConvergence, ProtocolViolation> {
    let failure_revision_id = FailureRevisionId::new(format!(
        "epv1:{}",
        stable_sha256(&[
            "execution-protocol-v1:validation-run-budget-exhausted",
            gate.gate_id.as_str(),
            repository_revision.as_str(),
            &gate.max_runs.to_string(),
        ])
    ));
    Ok(ValidationConvergence::new(
        failure_revision_id,
        repository_revision.clone(),
        ValidationConvergenceReason::GateRunBudgetExhausted {
            gate_id: gate.gate_id.clone(),
        },
    )?)
}

pub(super) fn review_convergence_failure_revision(
    convergence: &ReviewConvergenceV1,
) -> FailureRevisionId {
    FailureRevisionId::new(format!(
        "epv1:{}",
        stable_sha256(&[
            "execution-protocol-v1:review-convergence-failure-revision",
            convergence.convergence_id.as_str(),
            &convergence.convergence_hash,
        ])
    ))
}

pub(super) fn publication_convergence_failure_revision(
    convergence: &PublicationConvergenceV1,
) -> FailureRevisionId {
    FailureRevisionId::new(format!(
        "epv1:{}",
        stable_sha256(&[
            "execution-protocol-v1:publication-convergence-failure-revision",
            convergence.convergence_id.as_str(),
            &convergence.convergence_hash,
        ])
    ))
}

pub(super) fn review_blocked_terminal(
    code: &'static str,
    node_id: Option<NodeId>,
) -> (MissionResult, ProcessHealth, &'static str) {
    (
        MissionResult::BlockedNoDiff {
            failure: FirstFatalBlocker {
                category: "review".into(),
                code: code.into(),
                node_id,
            },
        },
        ProcessHealth::Healthy,
        code,
    )
}

pub(super) fn review_infrastructure_terminal(
    code: &'static str,
    node_id: Option<NodeId>,
) -> (MissionResult, ProcessHealth, &'static str) {
    (
        MissionResult::InfrastructureFailed {
            failure: FirstFatalBlocker {
                category: "infrastructure".into(),
                code: code.into(),
                node_id,
            },
        },
        ProcessHealth::Failed { code: code.into() },
        code,
    )
}

pub(super) fn external_review_reason_code(
    completion: &CompletionEvaluationV1,
) -> Result<String, ProtocolViolation> {
    let external = completion
        .criteria
        .iter()
        .filter_map(|(criterion_id, evaluation)| match &evaluation.status {
            CriterionCompletionStatusV1::ExternalReviewRequired {
                kind,
                requirement_code,
                detail_hash,
            } => Some((criterion_id, kind, requirement_code, detail_hash)),
            CriterionCompletionStatusV1::Satisfied { .. }
            | CriterionCompletionStatusV1::Unsatisfied { .. }
            | CriterionCompletionStatusV1::Uncertain { .. } => None,
        })
        .collect::<Vec<_>>();
    if external.is_empty() {
        return Err(ProtocolViolation::PublicationContract {
            code: "publication_external_review_authority_missing",
        });
    }
    let encoded =
        serde_json::to_vec(&external).map_err(|error| ProtocolViolation::EventSerialization {
            detail: error.to_string(),
        })?;
    Ok(format!(
        "external_review_required:{}",
        stable_sha256(&[
            "execution-protocol-v1:external-review-reason",
            &hex::encode(encoded),
        ])
    ))
}

pub(super) fn publication_eligibility_denial_is_stale(
    eligibility: &PublicationEligibilityRecord,
) -> bool {
    let PublicationEligibilityDispositionV1::Denied { failed_predicates } =
        &eligibility.disposition
    else {
        return false;
    };
    !failed_predicates.is_empty()
        && failed_predicates.iter().all(|predicate| {
            matches!(
                predicate,
                PublicationPredicateV1::CurrentRepositoryRevision
                    | PublicationPredicateV1::RequiredValidationCurrent
                    | PublicationPredicateV1::NoActiveValidationFailure
                    | PublicationPredicateV1::RemoteHeadUnchanged
            )
        })
}

pub(super) fn authoritative_publication_step(publication: &PublicationStateV1) -> PublicationStep {
    let Some(last) = publication.attempts.last() else {
        return PublicationStep::Commit;
    };
    match (&last.attempt.operation, last.observation.as_ref()) {
        (
            PublicationOperationV1::Commit,
            Some(PublicationAttemptObservationV1::Commit(CommitObservationV1 {
                outcome: CommitOutcomeV1::Confirmed { .. },
                ..
            })),
        ) => PublicationStep::Push,
        (
            PublicationOperationV1::Push,
            Some(PublicationAttemptObservationV1::Push(ExactLeasePushObservationV1 {
                outcome: ExactLeasePushOutcomeV1::Confirmed { .. },
                ..
            })),
        ) => PublicationStep::PullRequest,
        (PublicationOperationV1::Commit, _) => PublicationStep::Commit,
        (PublicationOperationV1::Push, _) => PublicationStep::Push,
        (PublicationOperationV1::PullRequest, _) => PublicationStep::PullRequest,
    }
}

pub(super) fn validation_repair_rerun_budget_exhausted_gate(
    validation: &ValidationState,
) -> Option<&ValidationGateV1> {
    validation.gate_order.iter().find_map(|gate_id| {
        let gate = validation.gates.get(gate_id)?;
        let completed_runs = validation
            .runs
            .values()
            .filter(|run| run.request.schedule.gate_id == *gate_id)
            .count() as u32;
        (completed_runs >= gate.max_runs).then_some(gate)
    })
}

pub(super) fn decide_phase5_mutation(
    state: &ExecutionState,
    node: &ExecutionNode,
    prepared_context: &PreparedTargetContext,
) -> Result<Option<ProtocolDecision>, ProtocolViolation> {
    let context = &prepared_context.manifest;
    if let Some(mutation_target) = state.mutation.current_target(&node.id) {
        if let Some(convergence) = &mutation_target.readiness_convergence {
            return Ok(Some(ProtocolDecision::Emit {
                event: GraphEvent::NodeFailed {
                    node_id: node.id.clone(),
                    failure_revision_id: convergence.failure_revision_id.clone(),
                    terminal: true,
                }
                .into(),
            }));
        }
        if let Some(convergence) = &mutation_target.convergence {
            return Ok(Some(ProtocolDecision::Emit {
                event: GraphEvent::NodeFailed {
                    node_id: node.id.clone(),
                    failure_revision_id: convergence.last_failure_revision_id.clone(),
                    terminal: true,
                }
                .into(),
            }));
        }
    }
    let (_, target, authoritative_context) =
        state.mutation_binding(&node.id, &context.context_manifest_id)?;
    if authoritative_context != context {
        return Err(ProtocolViolation::MutationContract {
            code: "mutation_prepared_context_not_authoritative",
        });
    }
    if context.repository_revision != state.repository_revision {
        let has_pending_verification = state.event_log.iter().any(|stored| {
            matches!(
                &stored.envelope.payload,
                DomainEvent::Mutation(MutationEvent::MutationVerified { evidence })
                    if evidence.node_id == node.id
                        && evidence.context_manifest_id == context.context_manifest_id
                        && evidence.repository_revision_after == state.repository_revision
            )
        });
        if !has_pending_verification {
            return Ok(None);
        }
    }
    let feasibility =
        state
            .event_log
            .iter()
            .rev()
            .find_map(|stored| match &stored.envelope.payload {
                DomainEvent::Mutation(MutationEvent::FeasibilityEvaluated { feasibility })
                    if feasibility.node_id == node.id
                        && feasibility.context_manifest_id == context.context_manifest_id =>
                {
                    Some(feasibility)
                }
                _ => None,
            });
    let Some(feasibility) = feasibility else {
        return Ok(Some(ProtocolDecision::Emit {
            event: MutationEvent::FeasibilityEvaluated {
                feasibility: evaluate_mutation_feasibility(node, &target, context)?,
            }
            .into(),
        }));
    };
    let mutation_target =
        state
            .mutation
            .current_target(&node.id)
            .ok_or(ProtocolViolation::MutationContract {
                code: "mutation_current_target_missing",
            })?;
    if mutation_target.context_manifest_id != context.context_manifest_id {
        return Err(ProtocolViolation::MutationContract {
            code: "mutation_current_target_context_mismatch",
        });
    }
    if feasibility.feasible_strategies().is_empty() {
        return Ok(Some(ProtocolDecision::Emit {
            event: MutationEvent::ReadinessConvergenceEvaluated {
                convergence: MutationReadinessConvergence::no_feasible_strategy(
                    &state.execution_id,
                    state.execution_attempt,
                    feasibility,
                )?,
            }
            .into(),
        }));
    }
    let policy = state
        .event_log
        .iter()
        .rev()
        .find_map(|stored| match &stored.envelope.payload {
            DomainEvent::Mutation(MutationEvent::AttemptPolicySelected { policy })
                if policy.node_id == node.id
                    && policy.context_manifest_id == context.context_manifest_id =>
            {
                Some(policy)
            }
            _ => None,
        });
    let Some(policy) = policy else {
        let previous =
            state
                .event_log
                .iter()
                .rev()
                .find_map(|stored| match &stored.envelope.payload {
                    DomainEvent::Mutation(MutationEvent::AttemptPolicySelected { policy })
                        if policy.node_id == node.id =>
                    {
                        Some(policy)
                    }
                    _ => None,
                });
        let policy = if let Some(previous) = previous {
            let previous_context = state
                .prepared_mutation_context(&previous.context_manifest_id)
                .ok_or(ProtocolViolation::MutationContract {
                    code: "mutation_rebuilt_previous_context_missing",
                })?;
            let failure = state.mutation_failure(&previous.attempt_id)?;
            select_rebuilt_mutation_policy(
                &state.execution_id,
                state.execution_attempt,
                node,
                &target,
                context,
                feasibility,
                &previous_context.manifest,
                previous,
                failure,
            )?
        } else {
            select_initial_mutation_policy(
                &state.execution_id,
                state.execution_attempt,
                node,
                &target,
                context,
                feasibility,
            )?
        };
        return Ok(Some(ProtocolDecision::Emit {
            event: MutationEvent::AttemptPolicySelected { policy }.into(),
        }));
    };
    let failure = state
        .event_log
        .iter()
        .rev()
        .find_map(|stored| match &stored.envelope.payload {
            DomainEvent::Mutation(
                MutationEvent::ActionRejected { failure }
                | MutationEvent::AttemptFailed { failure },
            ) if failure.attempt_id == policy.attempt_id => Some(failure),
            _ => None,
        });
    if let Some(failure) = failure {
        return match select_mutation_recovery(node, &target, context, feasibility, policy, failure)?
        {
            MutationRecoveryDecision::ModelRetry { policy }
            | MutationRecoveryDecision::SelectFallback { policy } => {
                Ok(Some(ProtocolDecision::Emit {
                    event: MutationEvent::AttemptPolicySelected { policy }.into(),
                }))
            }
            MutationRecoveryDecision::RebuildContext { drift } => {
                if node.kind == NodeKind::ValidationRepair {
                    Ok(Some(ProtocolDecision::Emit {
                        event: MutationEvent::ConvergenceEvaluated {
                            convergence: MutationConvergence::new(
                                policy,
                                failure,
                                MutationConvergenceReason::ContextRebuildUnavailable,
                            )?,
                        }
                        .into(),
                    }))
                } else {
                    Ok(Some(ProtocolDecision::Emit {
                        event: ImplementationEvent::TargetContextSuperseded {
                            supersession: Box::new(TargetContextSupersession::new(
                                prepared_context,
                                drift.observed_revision,
                            )?),
                        }
                        .into(),
                    }))
                }
            }
            MutationRecoveryDecision::NoSafeFallback { reason, .. } => {
                Ok(Some(ProtocolDecision::Emit {
                    event: MutationEvent::ConvergenceEvaluated {
                        convergence: MutationConvergence::new(policy, failure, reason)?,
                    }
                    .into(),
                }))
            }
        };
    }
    let attempt = mutation_target
        .attempts
        .get(&policy.attempt_index)
        .filter(|attempt| attempt.policy.attempt_id == policy.attempt_id)
        .ok_or(ProtocolViolation::MutationContract {
            code: "mutation_current_attempt_missing",
        })?;
    let candidate = attempt.candidate.as_ref();
    if candidate.is_none() {
        let Some(prepared) = attempt.active_action() else {
            let released_actions = attempt.released_action_count();
            if released_actions >= MUTATION_UNCONTACTED_RELEASE_RETRY_LIMIT.saturating_add(1) {
                let last_released_action_id = attempt
                    .last_released_action_id()
                    .ok_or(ProtocolViolation::MutationContract {
                        code: "mutation_last_released_action_missing",
                    })?
                    .clone();
                return Ok(Some(ProtocolDecision::Emit {
                    event: MutationEvent::ReadinessConvergenceEvaluated {
                        convergence:
                            MutationReadinessConvergence::uncontacted_action_retry_exhausted(
                                policy,
                                feasibility,
                                released_actions,
                                last_released_action_id,
                            )?,
                    }
                    .into(),
                }));
            }
            let remaining = state.planning_budget_remaining(&node.id)?;
            let admission_remaining = MutationAdmissionBudgetRemaining::new(
                remaining.model_calls,
                remaining.cost_micros,
                remaining.duration_ms,
            );
            if admission_remaining.is_exhausted() {
                return Ok(Some(ProtocolDecision::Emit {
                    event: MutationEvent::ReadinessConvergenceEvaluated {
                        convergence: MutationReadinessConvergence::admission_budget_exhausted(
                            policy,
                            feasibility,
                            admission_remaining,
                        )?,
                    }
                    .into(),
                }));
            }
            let (action_index, prior_released_action_id) =
                attempt
                    .next_action_binding()?
                    .ok_or(ProtocolViolation::MutationContract {
                        code: "mutation_action_retry_not_authorized",
                    })?;
            return Ok(Some(ProtocolDecision::Emit {
                event: MutationEvent::ActionPrepared {
                    prepared: Box::new(build_prepared_mutation_action_retry(
                        node,
                        &target,
                        context,
                        feasibility,
                        policy.clone(),
                        action_index,
                        prior_released_action_id,
                        remaining.cost_micros,
                        remaining.duration_ms,
                    )?),
                }
                .into(),
            }));
        };
        return Ok(Some(
            match state
                .budgets
                .model_calls
                .get(&prepared.admission.call_id)
                .map(|record| &record.state)
            {
                None => ProtocolDecision::Emit {
                    event: BudgetEvent::ModelCallAdmitted {
                        admission: prepared.admission.clone(),
                    }
                    .into(),
                },
                Some(ModelCallState::Admitted) => ProtocolDecision::Emit {
                    event: BudgetEvent::ModelCallReserved {
                        call_id: prepared.admission.call_id.clone(),
                    }
                    .into(),
                },
                Some(ModelCallState::Reserved) => ProtocolDecision::Perform {
                    effect: EffectRequest::Mutation(MutationEffectRequest::DispatchProvider {
                        request: Box::new(prepared.provider_request.clone()),
                    }),
                },
                Some(ModelCallState::Dispatched) => ProtocolDecision::Wait {
                    reason: WaitReason::ProviderReconciliation {
                        call_id: prepared.admission.call_id.clone(),
                    },
                },
                Some(ModelCallState::ReconciledConsumed { .. }) => ProtocolDecision::Wait {
                    reason: WaitReason::MutationObservation {
                        action_id: prepared.provider_request.action_id.clone(),
                    },
                },
                Some(ModelCallState::ReconciledReleased) => ProtocolDecision::Emit {
                    event: MutationEvent::ActionReleased {
                        action_id: prepared.provider_request.action_id.clone(),
                    }
                    .into(),
                },
            },
        ));
    }
    let candidate = candidate.expect("candidate presence was checked");
    let prepared = attempt
        .actions
        .values()
        .find(|action| {
            action.prepared.provider_request.action_id == candidate.action_id
                && !action.released_uncontacted
        })
        .map(|action| &action.prepared)
        .ok_or(ProtocolViolation::MutationContract {
            code: "mutation_candidate_action_missing",
        })?;
    let application =
        state
            .event_log
            .iter()
            .rev()
            .find_map(|stored| match &stored.envelope.payload {
                DomainEvent::Mutation(MutationEvent::ApplicationObserved {
                    request,
                    observation,
                }) if request.attempt_id == policy.attempt_id => Some((request, observation)),
                _ => None,
            });
    let Some((apply, observation)) = application else {
        return Ok(Some(ProtocolDecision::Perform {
            effect: EffectRequest::Mutation(MutationEffectRequest::ApplyMutation {
                request: Box::new(MutationApplyRequest::new(
                    prepared, candidate, &target, context,
                )?),
            }),
        }));
    };
    let verified = state
        .event_log
        .iter()
        .rev()
        .find_map(|stored| match &stored.envelope.payload {
            DomainEvent::Mutation(MutationEvent::MutationVerified { evidence })
                if evidence.attempt_id == policy.attempt_id =>
            {
                Some(evidence)
            }
            _ => None,
        });
    let Some(evidence) = verified else {
        return Ok(Some(ProtocolDecision::Perform {
            effect: EffectRequest::Mutation(MutationEffectRequest::VerifyMutation {
                request: Box::new(MutationVerifyRequest::new(apply, observation)?),
            }),
        }));
    };
    let mutation_proof = state.mutation_verification_proof(evidence)?;
    if state.proofs.get(&mutation_proof.id) != Some(&mutation_proof) {
        return Ok(Some(ProtocolDecision::Emit {
            event: EvidenceEvent::ProofRecorded {
                proof: mutation_proof,
            }
            .into(),
        }));
    }
    let proof = if node.kind == NodeKind::ValidationRepair {
        state.repair_verification_proof(evidence)?
    } else {
        mutation_proof
    };
    if state.proofs.get(&proof.id) != Some(&proof) {
        return Ok(Some(ProtocolDecision::Emit {
            event: EvidenceEvent::ProofRecorded { proof }.into(),
        }));
    }
    Ok(Some(ProtocolDecision::Emit {
        event: GraphEvent::NodeSucceeded {
            node_id: node.id.clone(),
            proof_id: proof.id,
        }
        .into(),
    }))
}

pub(super) fn decide_phase3_planning(
    state: &ExecutionState,
) -> Result<ProtocolDecision, ProtocolViolation> {
    let planning = state
        .planning
        .as_ref()
        .ok_or(ProtocolViolation::PlanningContract {
            code: "planning_state_missing",
        })?;
    let node =
        state
            .nodes
            .get(&planning.node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: planning.node_id.clone(),
            })?;

    if let Some(prepared) = &state.current_planning_action {
        return match state
            .budgets
            .model_calls
            .get(&prepared.admission.call_id)
            .map(|record| &record.state)
        {
            None => Ok(ProtocolDecision::Emit {
                event: BudgetEvent::ModelCallAdmitted {
                    admission: prepared.admission.clone(),
                }
                .into(),
            }),
            Some(ModelCallState::Admitted) => Ok(ProtocolDecision::Emit {
                event: BudgetEvent::ModelCallReserved {
                    call_id: prepared.admission.call_id.clone(),
                }
                .into(),
            }),
            Some(ModelCallState::Reserved) => Ok(ProtocolDecision::Perform {
                effect: EffectRequest::Planning(PlanningEffectRequest::DispatchProvider {
                    envelope: Box::new(prepared.envelope.clone()),
                }),
            }),
            Some(ModelCallState::Dispatched) => Ok(ProtocolDecision::Wait {
                reason: WaitReason::ProviderReconciliation {
                    call_id: prepared.admission.call_id.clone(),
                },
            }),
            Some(ModelCallState::ReconciledConsumed { .. }) => Ok(ProtocolDecision::Wait {
                reason: WaitReason::PlanningObservation {
                    action_id: prepared.envelope.action_id.clone(),
                },
            }),
            Some(ModelCallState::ReconciledReleased) => Ok(ProtocolDecision::Emit {
                event: PlanningEvent::ActionReleased {
                    action_id: prepared.envelope.action_id.clone(),
                }
                .into(),
            }),
        };
    }

    match &node.state {
        NodeState::Ready => {
            return Ok(ProtocolDecision::Emit {
                event: GraphEvent::NodeStarted {
                    node_id: node.id.clone(),
                    attempt: node.attempts_started.saturating_add(1),
                }
                .into(),
            });
        }
        NodeState::Succeeded { proof_id } => {
            if planning.accepted_no_op.is_some() {
                return Ok(ProtocolDecision::Finish {
                    result: CanonicalResult {
                        mission: MissionResult::SucceededNoOp {
                            no_op_proof_id: proof_id.clone(),
                        },
                        process_health: ProcessHealth::Healthy,
                        reason_code: "planning_proved_no_op".into(),
                        repository_revision: state.repository_revision.clone(),
                        remaining_work: state.unresolved_required_nodes().into_iter().collect(),
                    },
                });
            }
            return Ok(ProtocolDecision::Emit {
                event: LifecycleEvent::PositionAdvanced {
                    from: ProtocolStage::Planning,
                    to: ProtocolStage::Implementation,
                    proof_id: proof_id.clone(),
                }
                .into(),
            });
        }
        NodeState::FailedTerminal { .. } => {
            let convergence =
                planning
                    .convergence
                    .as_ref()
                    .ok_or(ProtocolViolation::PlanningContract {
                        code: "failed_planning_has_no_convergence",
                    })?;
            return Ok(ProtocolDecision::Finish {
                result: planning_terminal_result(state, planning, convergence),
            });
        }
        NodeState::Active { .. } => {}
        _ => {
            return Ok(ProtocolDecision::Wait {
                reason: WaitReason::NoRunnableNode {
                    stage: ProtocolStage::Planning,
                },
            });
        }
    }

    if let Some(plan) = &planning.accepted_plan {
        let proof = state.proofs.values().find(|proof| {
            proof.kind == ProofKind::PlanAccepted
                && proof.node_ids == [planning.node_id.clone()]
                && proof.detail_hash == plan_accepted_proof_hash(plan)
        });
        let Some(proof) = proof else {
            return Ok(ProtocolDecision::Emit {
                event: EvidenceEvent::ProofRecorded {
                    proof: state.planning_acceptance_proof(plan),
                }
                .into(),
            });
        };
        let graph_was_materialized = state.event_log.iter().any(|stored| {
            matches!(
                stored.envelope.payload,
                DomainEvent::Graph(GraphEvent::NodesAdded { ref plan_proof_id, .. })
                    if plan_proof_id == &proof.id
            )
        });
        if !graph_was_materialized {
            return Ok(ProtocolDecision::Emit {
                event: GraphEvent::NodesAdded {
                    plan_proof_id: proof.id.clone(),
                    nodes: state.materialized_planning_nodes(plan)?,
                }
                .into(),
            });
        }
        return Ok(ProtocolDecision::Emit {
            event: GraphEvent::NodeSucceeded {
                node_id: planning.node_id.clone(),
                proof_id: proof.id.clone(),
            }
            .into(),
        });
    }

    if let Some(no_op) = &planning.accepted_no_op {
        let proof = state.proofs.values().find(|proof| {
            proof.kind == ProofKind::NoOpSatisfied
                && proof.node_ids == [planning.node_id.clone()]
                && proof.detail_hash == no_op_satisfied_proof_hash(no_op)
        });
        let Some(proof) = proof else {
            return Ok(ProtocolDecision::Emit {
                event: EvidenceEvent::ProofRecorded {
                    proof: state.planning_no_op_proof(no_op),
                }
                .into(),
            });
        };
        return Ok(ProtocolDecision::Emit {
            event: GraphEvent::NodeSucceeded {
                node_id: planning.node_id.clone(),
                proof_id: proof.id.clone(),
            }
            .into(),
        });
    }

    if let Some(convergence) = &planning.convergence {
        let serialized = serde_json::to_string(convergence).map_err(|error| {
            ProtocolViolation::EventSerialization {
                detail: error.to_string(),
            }
        })?;
        return Ok(ProtocolDecision::Emit {
            event: GraphEvent::NodeFailed {
                node_id: planning.node_id.clone(),
                failure_revision_id: FailureRevisionId::new(format!(
                    "epv1:{}",
                    stable_sha256(&[
                        "execution-protocol-v1:planning-failure",
                        state.execution_id.as_str(),
                        &serialized,
                    ])
                )),
                terminal: true,
            }
            .into(),
        });
    }

    let remaining = state.planning_budget_remaining(&planning.node_id)?;
    if remaining.is_exhausted() {
        return Ok(ProtocolDecision::Emit {
            event: PlanningEvent::ConvergenceEvaluated {
                convergence: state.authoritative_planning_convergence(planning)?,
            }
            .into(),
        });
    }
    Ok(ProtocolDecision::Emit {
        event: PlanningEvent::ActionPrepared {
            prepared: Box::new(build_prepared_planning_action(state)?),
        }
        .into(),
    })
}

pub(super) fn planning_terminal_result(
    state: &ExecutionState,
    planning: &PlanningState,
    convergence: &PlanningConvergence,
) -> CanonicalResult {
    let (mission, reason_code) = match convergence {
        PlanningConvergence::InsufficientEvidence { .. } => (
            MissionResult::InsufficientEvidence {
                failure: FirstFatalBlocker {
                    category: "planning".into(),
                    code: "planning_insufficient_evidence".into(),
                    node_id: Some(planning.node_id.clone()),
                },
            },
            "planning_insufficient_evidence",
        ),
        PlanningConvergence::BudgetBlocked { .. } => (
            MissionResult::BudgetBlocked {
                node_id: planning.node_id.clone(),
                failure: FirstFatalBlocker {
                    category: "planning".into(),
                    code: "planning_budget_exhausted".into(),
                    node_id: Some(planning.node_id.clone()),
                },
            },
            "planning_budget_exhausted",
        ),
    };
    CanonicalResult {
        mission,
        process_health: ProcessHealth::Healthy,
        reason_code: reason_code.into(),
        repository_revision: state.repository_revision.clone(),
        remaining_work: state.unresolved_required_nodes().into_iter().collect(),
    }
}

pub(super) fn decide_phase2_discovery(
    state: &ExecutionState,
) -> Result<ProtocolDecision, ProtocolViolation> {
    let discovery = state
        .discovery
        .as_ref()
        .ok_or(ProtocolViolation::DiscoveryContract {
            code: "discovery_state_missing",
        })?;
    let node =
        state
            .nodes
            .get(&discovery.node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: discovery.node_id.clone(),
            })?;

    if let Some(prepared) = &state.current_discovery_action {
        return match state
            .budgets
            .model_calls
            .get(&prepared.admission.call_id)
            .map(|record| &record.state)
        {
            None => Ok(ProtocolDecision::Emit {
                event: BudgetEvent::ModelCallAdmitted {
                    admission: prepared.admission.clone(),
                }
                .into(),
            }),
            Some(ModelCallState::Admitted) => Ok(ProtocolDecision::Emit {
                event: BudgetEvent::ModelCallReserved {
                    call_id: prepared.admission.call_id.clone(),
                }
                .into(),
            }),
            Some(ModelCallState::Reserved) => Ok(ProtocolDecision::Perform {
                effect: EffectRequest::Discovery(DiscoveryEffectRequest::DispatchProvider {
                    envelope: Box::new(prepared.envelope.clone()),
                }),
            }),
            Some(ModelCallState::Dispatched) => Ok(ProtocolDecision::Wait {
                reason: WaitReason::ProviderReconciliation {
                    call_id: prepared.admission.call_id.clone(),
                },
            }),
            Some(ModelCallState::ReconciledConsumed { .. }) => Ok(ProtocolDecision::Wait {
                reason: WaitReason::DiscoveryObservation {
                    action_id: prepared.envelope.action_id.clone(),
                },
            }),
            Some(ModelCallState::ReconciledReleased) => Ok(ProtocolDecision::Emit {
                event: DiscoveryEvent::ActionReleased {
                    action_id: prepared.envelope.action_id.clone(),
                }
                .into(),
            }),
        };
    }

    match &node.state {
        NodeState::Ready => {
            return Ok(ProtocolDecision::Emit {
                event: GraphEvent::NodeStarted {
                    node_id: node.id.clone(),
                    attempt: node.attempts_started.saturating_add(1),
                }
                .into(),
            });
        }
        NodeState::Succeeded { proof_id } => {
            return Ok(ProtocolDecision::Emit {
                event: LifecycleEvent::PositionAdvanced {
                    from: ProtocolStage::Discovery,
                    to: ProtocolStage::Planning,
                    proof_id: proof_id.clone(),
                }
                .into(),
            });
        }
        NodeState::FailedTerminal { .. } => {
            let convergence =
                discovery
                    .convergence
                    .as_ref()
                    .ok_or(ProtocolViolation::DiscoveryContract {
                        code: "failed_discovery_has_no_convergence",
                    })?;
            let (mission, reason_code) = discovery_terminal_result(state, convergence)?;
            return Ok(ProtocolDecision::Finish {
                result: CanonicalResult {
                    mission,
                    process_health: ProcessHealth::Healthy,
                    reason_code: reason_code.into(),
                    repository_revision: state.repository_revision.clone(),
                    remaining_work: state.unresolved_required_nodes().into_iter().collect(),
                },
            });
        }
        NodeState::Active { .. } => {}
        _ => {
            return Ok(ProtocolDecision::Wait {
                reason: WaitReason::NoRunnableNode {
                    stage: ProtocolStage::Discovery,
                },
            });
        }
    }

    if let Some((search_id, candidates)) = next_candidate_projection(discovery)? {
        return Ok(ProtocolDecision::Emit {
            event: DiscoveryEvent::CandidatesRecorded {
                search_id,
                candidates,
            }
            .into(),
        });
    }

    if let Some(convergence) = &discovery.convergence {
        return match convergence {
            DiscoveryConvergence::EvidenceSufficientForDeterministicImpactMap { .. } => {
                Ok(ProtocolDecision::Emit {
                    event: DiscoveryEvent::ImpactMapRecorded {
                        action_id: None,
                        evidence: state.deterministic_discovery_impact_map()?,
                    }
                    .into(),
                })
            }
            DiscoveryConvergence::ImpactMapAccepted { evidence_id } => {
                let proof = state.proofs.values().find(|proof| {
                    proof.kind == ProofKind::DiscoveryImpactMap
                        && proof.node_ids == [discovery.node_id.clone()]
                        && proof.related_evidence_ids == [evidence_id.clone()]
                });
                if let Some(proof) = proof {
                    Ok(ProtocolDecision::Emit {
                        event: GraphEvent::NodeSucceeded {
                            node_id: discovery.node_id.clone(),
                            proof_id: proof.id.clone(),
                        }
                        .into(),
                    })
                } else {
                    let proof_id = ProofId::new(format!(
                        "epv1:{}",
                        stable_sha256(&[
                            "execution-protocol-v1:discovery-impact-proof",
                            state.execution_id.as_str(),
                            &state.execution_attempt.to_string(),
                            evidence_id.as_str(),
                        ])
                    ));
                    Ok(ProtocolDecision::Emit {
                        event: EvidenceEvent::ProofRecorded {
                            proof: ProofRecord {
                                id: proof_id,
                                kind: ProofKind::DiscoveryImpactMap,
                                repository_revision: state.repository_revision.clone(),
                                node_ids: vec![discovery.node_id.clone()],
                                related_proof_ids: Vec::new(),
                                related_evidence_ids: vec![evidence_id.clone()],
                                detail_hash: discovery_impact_map_proof_hash(evidence_id),
                            },
                        }
                        .into(),
                    })
                }
            }
            DiscoveryConvergence::InsufficientEvidence { .. }
            | DiscoveryConvergence::BudgetBlocked { .. } => {
                let serialized = serde_json::to_string(convergence).map_err(|error| {
                    ProtocolViolation::EventSerialization {
                        detail: error.to_string(),
                    }
                })?;
                Ok(ProtocolDecision::Emit {
                    event: GraphEvent::NodeFailed {
                        node_id: discovery.node_id.clone(),
                        failure_revision_id: FailureRevisionId::new(format!(
                            "epv1:{}",
                            stable_sha256(&[
                                "execution-protocol-v1:discovery-failure",
                                state.execution_id.as_str(),
                                &serialized,
                            ])
                        )),
                        terminal: true,
                    }
                    .into(),
                })
            }
        };
    }

    let remaining = state.discovery_budget_remaining(&discovery.node_id)?;
    match select_next_discovery_step(discovery, remaining.admissible_model_calls()) {
        DiscoveryNextStep::Action(_) => Ok(ProtocolDecision::Emit {
            event: DiscoveryEvent::ActionPrepared {
                prepared: Box::new(build_prepared_discovery_action(state)?),
            }
            .into(),
        }),
        DiscoveryNextStep::Converge(convergence) => Ok(ProtocolDecision::Emit {
            event: DiscoveryEvent::ConvergenceEvaluated { convergence }.into(),
        }),
    }
}

pub(super) fn next_candidate_projection(
    discovery: &DiscoveryState,
) -> Result<Option<(SearchId, Vec<CandidatePathEvidence>)>, ProtocolViolation> {
    for search_id in discovery.completed_searches.keys() {
        let candidates = canonical_candidate_projection(discovery, search_id)?;
        if !candidates.is_empty() {
            return Ok(Some((search_id.clone(), candidates)));
        }
    }
    Ok(None)
}

pub(super) fn canonical_candidate_projection(
    discovery: &DiscoveryState,
    search_id: &SearchId,
) -> Result<Vec<CandidatePathEvidence>, ProtocolViolation> {
    let search = discovery.completed_searches.get(search_id).ok_or(
        ProtocolViolation::DiscoveryContract {
            code: "candidate_source_search_missing",
        },
    )?;
    let mut next_rank = discovery
        .candidates
        .values()
        .map(|candidate| candidate.rank)
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    let mut remaining_new = MAX_DISCOVERY_CANDIDATES.saturating_sub(discovery.candidates.len());
    let mut projected = Vec::new();
    for path in &search.matched_paths {
        let mut candidate = if let Some(existing) = discovery.candidates.get(path) {
            existing.clone()
        } else {
            if remaining_new == 0 {
                continue;
            }
            remaining_new = remaining_new.saturating_sub(1);
            let rank = next_rank;
            next_rank = next_rank.saturating_add(1);
            CandidatePathEvidence {
                schema_version: DISCOVERY_SCHEMA_VERSION,
                evidence_id: EvidenceId::new("pending:candidate-evidence"),
                producer_node_id: discovery.node_id.clone(),
                repository_revision: discovery.repository_revision.clone(),
                path: path.clone(),
                rank,
                reasons: BTreeSet::new(),
                source_search_ids: BTreeSet::new(),
                criterion_ids: BTreeSet::new(),
            }
        };
        candidate.reasons.insert(CandidateReason::SearchMatch);
        candidate.source_search_ids.insert(search_id.clone());
        candidate
            .criterion_ids
            .extend(search.request.criterion_ids.iter().cloned());
        candidate = candidate.canonicalize_id()?;
        if discovery.candidates.get(path) != Some(&candidate) {
            projected.push(candidate);
        }
    }
    Ok(projected)
}

pub(super) fn discovery_terminal_result(
    state: &ExecutionState,
    convergence: &DiscoveryConvergence,
) -> Result<(MissionResult, &'static str), ProtocolViolation> {
    let discovery_node = NodeId::new("protocol-v1:discovery");
    let blocker = |code: &'static str| FirstFatalBlocker {
        category: "discovery".into(),
        code: code.into(),
        node_id: Some(discovery_node.clone()),
    };
    match convergence {
        DiscoveryConvergence::InsufficientEvidence { .. } => Ok((
            MissionResult::InsufficientEvidence {
                failure: blocker("insufficient_discovery_evidence"),
            },
            "insufficient_discovery_evidence",
        )),
        DiscoveryConvergence::BudgetBlocked { .. } => {
            if !state.discovery_budget_is_exhausted(&discovery_node)? {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "discovery_budget_block_without_exact_exhaustion",
                });
            }
            Ok((
                MissionResult::BudgetBlocked {
                    node_id: discovery_node.clone(),
                    failure: blocker("discovery_budget_exhausted"),
                },
                "discovery_budget_exhausted",
            ))
        }
        DiscoveryConvergence::ImpactMapAccepted { .. }
        | DiscoveryConvergence::EvidenceSufficientForDeterministicImpactMap { .. } => {
            Err(ProtocolViolation::DiscoveryContract {
                code: "successful_discovery_cannot_resolve_terminal_failure",
            })
        }
    }
}
