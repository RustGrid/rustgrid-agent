use super::*;

impl ExecutionState {
    pub(super) fn apply_review_event(
        &mut self,
        event: &ReviewEvent,
    ) -> Result<(), ProtocolViolation> {
        if self.stage() != ProtocolStage::Review {
            return Err(ProtocolViolation::ReviewContract {
                code: "review_event_outside_review",
            });
        }
        self.validate_review_event_authority(event)?;
        let policy = self
            .finalization_policy
            .as_ref()
            .ok_or(ProtocolViolation::ReviewContract {
                code: "finalization_policy_missing",
            })?
            .clone();
        let plan = self
            .planning
            .as_ref()
            .and_then(|planning| planning.accepted_plan.as_ref())
            .ok_or(ProtocolViolation::ReviewContract {
                code: "review_accepted_plan_missing",
            })?
            .clone();
        let next_repository_revision = match event {
            ReviewEvent::ConvergenceEvaluated {
                convergence:
                    ReviewConvergenceV1 {
                        reason:
                            ReviewConvergenceReasonV1::RepositoryDrift {
                                observed_revision, ..
                            },
                        ..
                    },
            } => (observed_revision != &self.repository_revision)
                .then_some(observed_revision.clone()),
            _ => None,
        };
        self.review
            .as_mut()
            .ok_or(ProtocolViolation::ReviewContract {
                code: "review_state_missing",
            })?
            .apply(event, &plan, &policy)?;
        if let Some(repository_revision) = next_repository_revision {
            self.repository_revision = repository_revision;
        }
        self.refresh_review_step();
        Ok(())
    }

    pub(super) fn validate_review_event_authority(
        &self,
        event: &ReviewEvent,
    ) -> Result<(), ProtocolViolation> {
        let review = self
            .review
            .as_ref()
            .ok_or(ProtocolViolation::ReviewContract {
                code: "review_state_missing",
            })?;
        let policy =
            self.finalization_policy
                .as_ref()
                .ok_or(ProtocolViolation::ReviewContract {
                    code: "finalization_policy_missing",
                })?;
        let plan = self
            .planning
            .as_ref()
            .and_then(|planning| planning.accepted_plan.as_ref())
            .ok_or(ProtocolViolation::ReviewContract {
                code: "review_accepted_plan_missing",
            })?;
        if review.repository_revision != self.repository_revision
            || review.ancestry != self.engineering_ancestry()?
        {
            return Err(ProtocolViolation::ReviewContract {
                code: "review_ancestry_not_current",
            });
        }
        let active = self.active_node();
        match event {
            ReviewEvent::DiffManifestRequested { request } => {
                let node = active.filter(|node| node.kind == NodeKind::Review).ok_or(
                    ProtocolViolation::ReviewContract {
                        code: "diff_manifest_request_without_review_owner",
                    },
                )?;
                let expected =
                    DiffManifestRequestV1::new(node.id.clone(), plan, &review.ancestry, policy)?;
                if request != &expected {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "diff_manifest_request_not_canonical",
                    });
                }
            }
            ReviewEvent::DiffManifestBuildFailed { failure } => {
                let node = active.filter(|node| node.kind == NodeKind::Review).ok_or(
                    ProtocolViolation::ReviewContract {
                        code: "diff_manifest_failure_without_review_owner",
                    },
                )?;
                let request =
                    review
                        .diff_request
                        .as_ref()
                        .ok_or(ProtocolViolation::ReviewContract {
                            code: "diff_manifest_failure_without_request",
                        })?;
                failure.validate_against(request)?;
                if node.id != request.review_node_id
                    || !matches!(
                        decide_phase7_review(self)?,
                        ProtocolDecision::Perform {
                            effect: EffectRequest::Review(
                                ReviewEffectRequest::BuildDiffManifest {
                                    request: expected,
                                },
                            ),
                        } if *expected == *request
                    )
                {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "diff_manifest_failure_not_current",
                    });
                }
            }
            ReviewEvent::DiffManifestRecorded { manifest } => {
                if active.is_none_or(|node| node.kind != NodeKind::Review) {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "diff_manifest_without_review_owner",
                    });
                }
                let request =
                    review
                        .diff_request
                        .as_ref()
                        .ok_or(ProtocolViolation::ReviewContract {
                            code: "diff_manifest_without_request",
                        })?;
                manifest.validate_against(request, plan)?;
            }
            ReviewEvent::ActionPrepared { prepared } => {
                let node = active.ok_or(ProtocolViolation::ReviewContract {
                    code: "review_action_without_owner",
                })?;
                if !matches!(node.kind, NodeKind::Review | NodeKind::CompletionEvaluation) {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_action_wrong_owner",
                    });
                }
                let expected = prepare_phase7_review_action(self, review, policy, plan, node)?;
                if !matches!(
                    expected,
                    ProtocolDecision::Emit {
                        event: DomainEvent::Review(ReviewEvent::ActionPrepared {
                            prepared: expected
                        })
                    } if *expected == **prepared
                ) {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_action_not_canonical",
                    });
                }
            }
            ReviewEvent::ActionReleased { action_id } => {
                let prepared =
                    review
                        .actions
                        .get(action_id)
                        .ok_or(ProtocolViolation::ReviewContract {
                            code: "review_action_release_unknown",
                        })?;
                if self
                    .budgets
                    .model_calls
                    .get(&prepared.admission.call_id)
                    .is_none_or(|record| record.state != ModelCallState::ReconciledReleased)
                {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_action_release_without_reconciliation",
                    });
                }
            }
            ReviewEvent::ActionRejected { action_id, .. } => {
                let prepared =
                    review
                        .actions
                        .get(action_id)
                        .ok_or(ProtocolViolation::ReviewContract {
                            code: "review_action_rejection_unknown",
                        })?;
                if self
                    .budgets
                    .model_calls
                    .get(&prepared.admission.call_id)
                    .is_none_or(|record| {
                        !matches!(record.state, ModelCallState::ReconciledConsumed { .. })
                    })
                {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_action_rejection_before_consumed_call",
                    });
                }
            }
            ReviewEvent::DiffPageReviewed { observation } => {
                let node = active.filter(|node| node.kind == NodeKind::Review).ok_or(
                    ProtocolViolation::ReviewContract {
                        code: "diff_review_observation_without_review_owner",
                    },
                )?;
                let prepared = review.actions.get(&observation.action_id).ok_or(
                    ProtocolViolation::ReviewContract {
                        code: "diff_review_observation_action_missing",
                    },
                )?;
                if observation.node_id != node.id
                    || self
                        .budgets
                        .model_calls
                        .get(&prepared.admission.call_id)
                        .is_none_or(|record| {
                            !matches!(record.state, ModelCallState::ReconciledConsumed { .. })
                        })
                {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "diff_review_observation_before_consumed_call",
                    });
                }
            }
            ReviewEvent::DiffReviewRecorded { review: supplied } => {
                if active.is_none_or(|node| node.kind != NodeKind::Review) {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "diff_review_without_review_owner",
                    });
                }
                let manifest =
                    review
                        .diff_manifest
                        .as_deref()
                        .ok_or(ProtocolViolation::ReviewContract {
                            code: "diff_review_manifest_missing",
                        })?;
                if **supplied != DiffReviewV1::aggregate(manifest, &review.page_reviews)? {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "diff_review_not_canonical",
                    });
                }
            }
            ReviewEvent::CompletionEvaluationRecorded { evaluation } => {
                let node = active
                    .filter(|node| node.kind == NodeKind::CompletionEvaluation)
                    .ok_or(ProtocolViolation::ReviewContract {
                        code: "completion_evaluation_without_owner",
                    })?;
                let prepared = review.actions.get(&evaluation.action_id).ok_or(
                    ProtocolViolation::ReviewContract {
                        code: "completion_evaluation_action_missing",
                    },
                )?;
                if evaluation.node_id != node.id
                    || self
                        .budgets
                        .model_calls
                        .get(&prepared.admission.call_id)
                        .is_none_or(|record| {
                            !matches!(record.state, ModelCallState::ReconciledConsumed { .. })
                        })
                {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "completion_evaluation_before_consumed_call",
                    });
                }
            }
            ReviewEvent::PublicationAuthorityRequested { request } => {
                let completion =
                    review
                        .completion
                        .as_deref()
                        .ok_or(ProtocolViolation::ReviewContract {
                            code: "publication_authority_completion_missing",
                        })?;
                if active.is_some()
                    || self.has_open_model_call()
                    || request != &PublicationAuthorityRequestV1::new(policy, completion)?
                {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "publication_authority_request_not_canonical",
                    });
                }
            }
            ReviewEvent::PublicationAuthorityObservationFailed { failure } => {
                let request =
                    review
                        .authority_request
                        .as_ref()
                        .ok_or(ProtocolViolation::ReviewContract {
                            code: "publication_authority_failure_without_request",
                        })?;
                failure.validate_against(request)?;
                if active.is_some()
                    || self.has_open_model_call()
                    || !matches!(
                        decide_phase7_review(self)?,
                        ProtocolDecision::Perform {
                            effect: EffectRequest::Review(
                                ReviewEffectRequest::ObservePublicationAuthority {
                                    request: expected,
                                },
                            ),
                        } if *expected == *request
                    )
                {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "publication_authority_failure_not_current",
                    });
                }
            }
            ReviewEvent::PublicationAuthorityObserved { observation } => {
                let request =
                    review
                        .authority_request
                        .as_ref()
                        .ok_or(ProtocolViolation::ReviewContract {
                            code: "publication_authority_request_missing",
                        })?;
                observation.validate_against(request)?;
            }
            ReviewEvent::PublicationEligibilityEvaluated { eligibility } => {
                if active.is_some() || self.has_open_model_call() {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "publication_eligibility_with_active_work",
                    });
                }
                let manifest =
                    review
                        .diff_manifest
                        .as_deref()
                        .ok_or(ProtocolViolation::ReviewContract {
                            code: "publication_eligibility_manifest_missing",
                        })?;
                let diff_review =
                    review
                        .diff_review
                        .as_deref()
                        .ok_or(ProtocolViolation::ReviewContract {
                            code: "publication_eligibility_review_missing",
                        })?;
                let completion =
                    review
                        .completion
                        .as_deref()
                        .ok_or(ProtocolViolation::ReviewContract {
                            code: "publication_eligibility_completion_missing",
                        })?;
                let authority =
                    review
                        .authority
                        .as_ref()
                        .ok_or(ProtocolViolation::ReviewContract {
                            code: "publication_eligibility_authority_missing",
                        })?;
                let expected = PublicationEligibilityRecord::new(
                    policy,
                    &review.ancestry,
                    manifest,
                    diff_review,
                    self.review_completion_proof()?.id,
                    completion,
                    self.completion_evaluation_proof()?.id,
                    authority,
                    self.publication_eligibility_facts(&review.ancestry)?,
                )?;
                if **eligibility != expected {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "publication_eligibility_not_canonical",
                    });
                }
            }
            ReviewEvent::ConvergenceEvaluated { convergence } => {
                convergence.validate()?;
                if convergence.repository_revision != self.repository_revision
                    || convergence.policy_id != policy.policy_id
                {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_convergence_not_current",
                    });
                }
                let ProtocolDecision::Emit {
                    event:
                        DomainEvent::Review(ReviewEvent::ConvergenceEvaluated {
                            convergence: expected,
                        }),
                } = decide_phase7_review(self)?
                else {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_convergence_not_authoritative",
                    });
                };
                if convergence != &expected {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "review_convergence_not_authoritative",
                    });
                }
            }
        }
        Ok(())
    }

    pub(super) fn pending_review_drift_revision_adoption(&self) -> Result<bool, ProtocolViolation> {
        let Some(review) = &self.review else {
            return Ok(false);
        };
        if review.repository_revision == self.repository_revision
            || !matches!(
                self.stage(),
                ProtocolStage::Review | ProtocolStage::Terminal
            )
        {
            return Ok(false);
        }
        let Some(request) = &review.diff_request else {
            return Ok(false);
        };
        let Some(failure) = &review.diff_manifest_failure else {
            return Ok(false);
        };
        let Some(convergence) = &review.convergence else {
            return Ok(false);
        };
        let DiffManifestEffectFailureReasonV1::RepositoryDrift {
            observed_revision,
            observed_repository_fingerprint,
        } = &failure.reason
        else {
            return Ok(false);
        };
        let ReviewConvergenceReasonV1::RepositoryDrift {
            observed_revision: convergence_revision,
            failure_id,
            failure_hash,
        } = &convergence.reason
        else {
            return Ok(false);
        };
        Ok(request.repository_revision == review.repository_revision
            && request.repository_fingerprint == review.ancestry.repository_fingerprint
            && failure.repository_revision == review.repository_revision
            && failure.repository_fingerprint == review.ancestry.repository_fingerprint
            && failure.validate_against(request).is_ok()
            && (observed_revision != &review.repository_revision
                || observed_repository_fingerprint != &review.ancestry.repository_fingerprint)
            && observed_revision == convergence_revision
            && failure_id == &failure.failure_id
            && failure_hash == &failure.failure_hash
            && observed_revision == &self.repository_revision
            && convergence.repository_revision == review.repository_revision
            && convergence.policy_id == review.policy_id
            && self.event_log.iter().any(|stored| {
                matches!(
                    &stored.envelope.payload,
                    DomainEvent::Review(ReviewEvent::DiffManifestBuildFailed {
                        failure: recorded,
                    }) if recorded == failure
                )
            })
            && self.event_log.iter().any(|stored| {
                matches!(
                    &stored.envelope.payload,
                    DomainEvent::Review(ReviewEvent::ConvergenceEvaluated {
                        convergence: recorded,
                    }) if recorded == convergence
                )
            }))
    }

    pub(super) fn review_completion_proof(&self) -> Result<ProofRecord, ProtocolViolation> {
        let review = self
            .review
            .as_ref()
            .ok_or(ProtocolViolation::ReviewContract {
                code: "review_state_missing",
            })?;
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
        if diff_review.disposition != DiffReviewDispositionV1::Accepted {
            return Err(ProtocolViolation::ReviewContract {
                code: "review_completion_not_accepted",
            });
        }
        let required = self.required_validation_proof()?;
        if self.proofs.get(&required.id) != Some(&required) {
            return Err(ProtocolViolation::ReviewContract {
                code: "review_required_validation_proof_missing",
            });
        }
        let mut related_evidence_ids = vec![
            EvidenceId::new(manifest.manifest_id.as_str()),
            EvidenceId::new(diff_review.review_id.as_str()),
        ];
        related_evidence_ids.extend(
            diff_review
                .ordered_page_review_ids
                .iter()
                .map(|id| EvidenceId::new(id.as_str())),
        );
        related_evidence_ids.sort();
        related_evidence_ids.dedup();
        let node_ids = vec![review.review_node_id.clone()];
        let related_proof_ids = vec![required.id];
        self.phase7_proof(
            ProofKind::ReviewCompleted,
            node_ids,
            related_proof_ids,
            related_evidence_ids,
            &(
                &manifest.manifest_id,
                &manifest.diff_hash,
                &diff_review.review_id,
                &diff_review.review_hash,
                &review.ancestry.ancestry_hash,
            ),
        )
    }

    pub(super) fn refresh_review_step(&mut self) {
        if self.stage() != ProtocolStage::Review {
            return;
        }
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
        self.position = ProtocolPosition::Review(step);
    }

    pub(super) fn authoritative_review_terminal_result(
        &self,
    ) -> Result<CanonicalResult, ProtocolViolation> {
        let review = self
            .review
            .as_ref()
            .ok_or(ProtocolViolation::ReviewContract {
                code: "review_state_missing",
            })?;
        let convergence = review
            .convergence
            .as_ref()
            .ok_or(ProtocolViolation::ReviewContract {
                code: "review_terminal_without_convergence",
            })?;
        convergence.validate()?;
        if convergence.repository_revision != self.repository_revision
            && !self.pending_review_drift_revision_adoption()?
        {
            return Err(ProtocolViolation::ReviewContract {
                code: "review_terminal_revision_mismatch",
            });
        }
        let failure_revision_id = review_convergence_failure_revision(convergence);
        let owner_node_id = match &convergence.reason {
            ReviewConvergenceReasonV1::ReviewBudgetExhausted { node_id }
            | ReviewConvergenceReasonV1::CompletionBudgetExhausted { node_id }
            | ReviewConvergenceReasonV1::ProviderProtocolExhausted { node_id }
            | ReviewConvergenceReasonV1::UncontactedReleaseRetryExhausted { node_id, .. } => {
                Some(node_id.clone())
            }
            ReviewConvergenceReasonV1::DiffManifestLimitExceeded { .. }
            | ReviewConvergenceReasonV1::ArtifactDurabilityFailed { .. }
            | ReviewConvergenceReasonV1::DiffReviewBlocked { .. } => {
                Some(review.review_node_id.clone())
            }
            ReviewConvergenceReasonV1::CompletionIncomplete { .. } => {
                Some(review.completion_node_id.clone())
            }
            ReviewConvergenceReasonV1::RepositoryDrift { .. }
            | ReviewConvergenceReasonV1::PublicationAuthorityUnavailable { .. }
            | ReviewConvergenceReasonV1::PublicationEligibilityDenied { .. } => None,
        };
        if let Some(node_id) = owner_node_id.as_ref() {
            let node = self
                .nodes
                .get(node_id)
                .ok_or_else(|| ProtocolViolation::UnknownNode {
                    node_id: node_id.clone(),
                })?;
            if !matches!(
                &node.state,
                NodeState::FailedTerminal {
                    failure_revision_id: actual,
                } if actual == &failure_revision_id
            ) {
                return Err(ProtocolViolation::ReviewContract {
                    code: "review_terminal_node_failure_missing",
                });
            }
        }

        let (mission, process_health, reason_code) = match &convergence.reason {
            ReviewConvergenceReasonV1::ReviewBudgetExhausted { node_id } => {
                let code = "review_budget_exhausted";
                (
                    MissionResult::BudgetBlocked {
                        node_id: node_id.clone(),
                        failure: FirstFatalBlocker {
                            category: "budget".into(),
                            code: code.into(),
                            node_id: Some(node_id.clone()),
                        },
                    },
                    ProcessHealth::Healthy,
                    code,
                )
            }
            ReviewConvergenceReasonV1::CompletionBudgetExhausted { node_id } => {
                let code = "completion_budget_exhausted";
                (
                    MissionResult::BudgetBlocked {
                        node_id: node_id.clone(),
                        failure: FirstFatalBlocker {
                            category: "budget".into(),
                            code: code.into(),
                            node_id: Some(node_id.clone()),
                        },
                    },
                    ProcessHealth::Healthy,
                    code,
                )
            }
            ReviewConvergenceReasonV1::RepositoryDrift { .. } => {
                let code = "review_repository_drift";
                (
                    MissionResult::ValidationFailed {
                        failure: FirstFatalBlocker {
                            category: "validation".into(),
                            code: code.into(),
                            node_id: None,
                        },
                    },
                    ProcessHealth::Healthy,
                    code,
                )
            }
            ReviewConvergenceReasonV1::ArtifactDurabilityFailed { .. } => {
                review_infrastructure_terminal("review_artifact_durability_failed", owner_node_id)
            }
            ReviewConvergenceReasonV1::ProviderProtocolExhausted { .. } => {
                review_infrastructure_terminal("review_provider_protocol_exhausted", owner_node_id)
            }
            ReviewConvergenceReasonV1::UncontactedReleaseRetryExhausted { .. } => {
                review_infrastructure_terminal(
                    "review_uncontacted_release_retry_exhausted",
                    owner_node_id,
                )
            }
            ReviewConvergenceReasonV1::PublicationAuthorityUnavailable { .. } => {
                review_infrastructure_terminal("publication_authority_unavailable", None)
            }
            ReviewConvergenceReasonV1::DiffManifestLimitExceeded { .. } => {
                review_blocked_terminal("review_diff_manifest_limit_exceeded", owner_node_id)
            }
            ReviewConvergenceReasonV1::DiffReviewBlocked { .. } => {
                review_blocked_terminal("review_diff_blocked", owner_node_id)
            }
            ReviewConvergenceReasonV1::CompletionIncomplete { .. } => {
                review_blocked_terminal("completion_incomplete", owner_node_id)
            }
            ReviewConvergenceReasonV1::PublicationEligibilityDenied { eligibility_id } => {
                let eligibility =
                    review
                        .eligibility
                        .as_deref()
                        .ok_or(ProtocolViolation::ReviewContract {
                            code: "publication_eligibility_denial_missing",
                        })?;
                if &eligibility.eligibility_id != eligibility_id {
                    return Err(ProtocolViolation::ReviewContract {
                        code: "publication_eligibility_denial_mismatch",
                    });
                }
                if publication_eligibility_denial_is_stale(eligibility) {
                    let remote_moved = matches!(
                        &eligibility.disposition,
                        PublicationEligibilityDispositionV1::Denied { failed_predicates }
                            if failed_predicates
                                .contains(&PublicationPredicateV1::RemoteHeadUnchanged)
                    );
                    let code = if remote_moved {
                        "publication_remote_head_moved"
                    } else {
                        "publication_validation_stale"
                    };
                    (
                        MissionResult::ValidationFailed {
                            failure: FirstFatalBlocker {
                                category: "validation".into(),
                                code: code.into(),
                                node_id: None,
                            },
                        },
                        ProcessHealth::Healthy,
                        code,
                    )
                } else {
                    review_blocked_terminal("publication_eligibility_denied", None)
                }
            }
        };
        Ok(CanonicalResult {
            mission,
            process_health,
            reason_code: reason_code.into(),
            repository_revision: self.repository_revision.clone(),
            remaining_work: self.unresolved_required_nodes().into_iter().collect(),
        })
    }
}
