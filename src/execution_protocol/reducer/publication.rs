use super::*;

impl ExecutionState {
    pub(super) fn publication_eligibility_facts(
        &self,
        ancestry: &EngineeringAncestryV1,
    ) -> Result<PublicationEligibilityFactsV1, ProtocolViolation> {
        let required_implementation_satisfied = ancestry == &self.engineering_ancestry()?
            && self
                .required_nodes(NodeKind::Implementation)
                .into_iter()
                .all(|node| matches!(node.state, NodeState::Succeeded { .. }));
        let required = self.required_validation_proof()?;
        Ok(PublicationEligibilityFactsV1 {
            required_implementation_satisfied,
            required_validation_current: self.proofs.get(&required.id) == Some(&required),
            no_active_validation_failure: self
                .validation
                .as_ref()
                .is_none_or(|validation| validation.current_failure().is_none()),
            no_active_work_or_reservation: self.active_node().is_none()
                && !self.has_open_model_call(),
        })
    }

    pub(super) fn apply_publication_event(
        &mut self,
        event: &PublicationEvent,
    ) -> Result<(), ProtocolViolation> {
        if self.stage() != ProtocolStage::Publication {
            return Err(ProtocolViolation::PublicationContract {
                code: "publication_event_outside_publication",
            });
        }
        self.validate_publication_event_authority(event)?;
        let contract = self
            .finalization_policy
            .as_ref()
            .ok_or(ProtocolViolation::PublicationContract {
                code: "finalization_policy_missing",
            })?
            .publication
            .clone();
        let eligibility = self
            .review
            .as_ref()
            .and_then(|review| review.eligibility.as_deref())
            .ok_or(ProtocolViolation::PublicationContract {
                code: "publication_eligibility_missing",
            })?
            .clone();
        self.publication
            .as_mut()
            .ok_or(ProtocolViolation::PublicationContract {
                code: "publication_state_missing",
            })?
            .apply(event, &contract, &eligibility)?;
        self.refresh_publication_step();
        Ok(())
    }

    pub(super) fn validate_publication_event_authority(
        &self,
        event: &PublicationEvent,
    ) -> Result<(), ProtocolViolation> {
        let node = self
            .active_node()
            .filter(|node| node.kind == NodeKind::Publication)
            .ok_or(ProtocolViolation::PublicationContract {
                code: "publication_event_without_active_owner",
            })?;
        let policy =
            self.finalization_policy
                .as_ref()
                .ok_or(ProtocolViolation::PublicationContract {
                    code: "finalization_policy_missing",
                })?;
        let review = self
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
        let publication =
            self.publication
                .as_ref()
                .ok_or(ProtocolViolation::PublicationContract {
                    code: "publication_state_missing",
                })?;
        if node.id != publication.publication_node_id
            || node.id != self.single_required_node_id(NodeKind::Publication)?
            || publication.repository_revision != self.repository_revision
        {
            return Err(ProtocolViolation::PublicationContract {
                code: "publication_owner_binding_mismatch",
            });
        }
        match event {
            PublicationEvent::CommitIntentPersisted { intent } => {
                let manifest = review.diff_manifest.as_deref().ok_or(
                    ProtocolViolation::PublicationContract {
                        code: "publication_diff_manifest_missing",
                    },
                )?;
                let authority =
                    review
                        .authority
                        .as_ref()
                        .ok_or(ProtocolViolation::PublicationContract {
                            code: "publication_authority_missing",
                        })?;
                let tree =
                    CommitTreeBindingV1::from_review_authority(eligibility, manifest, authority)?;
                let expected =
                    publication.prepare_commit_intent(&policy.publication, eligibility, tree)?;
                if intent != &expected {
                    return Err(ProtocolViolation::PublicationContract {
                        code: "publication_commit_intent_not_canonical",
                    });
                }
            }
            PublicationEvent::PushIntentPersisted { intent } => {
                let expected = publication.prepare_push_intent(&policy.publication, eligibility)?;
                if intent != &expected {
                    return Err(ProtocolViolation::PublicationContract {
                        code: "publication_push_intent_not_canonical",
                    });
                }
            }
            PublicationEvent::PullRequestIntentPersisted { intent } => {
                let material = publication_pull_request_material(publication)?;
                let expected = publication.prepare_pull_request_intent(
                    &policy.publication,
                    eligibility,
                    &material,
                )?;
                if intent != &expected {
                    return Err(ProtocolViolation::PublicationContract {
                        code: "publication_pull_request_intent_not_canonical",
                    });
                }
            }
            PublicationEvent::CommitObserved { observation } => {
                let Some(PublicationAttemptRecordV1 {
                    intent: PublicationAttemptIntentV1::Commit(intent),
                    observation: None,
                    ..
                }) = publication.attempts.last()
                else {
                    return Err(ProtocolViolation::PublicationContract {
                        code: "commit_observation_without_current_intent",
                    });
                };
                observation.validate_against(intent)?;
            }
            PublicationEvent::PushObserved { observation } => {
                let Some(PublicationAttemptRecordV1 {
                    intent: PublicationAttemptIntentV1::Push(intent),
                    observation: None,
                    ..
                }) = publication.attempts.last()
                else {
                    return Err(ProtocolViolation::PublicationContract {
                        code: "push_observation_without_current_intent",
                    });
                };
                observation.validate_against(intent)?;
            }
            PublicationEvent::PullRequestObserved { observation } => {
                let Some(PublicationAttemptRecordV1 {
                    intent: PublicationAttemptIntentV1::PullRequest(intent),
                    observation: None,
                    ..
                }) = publication.attempts.last()
                else {
                    return Err(ProtocolViolation::PublicationContract {
                        code: "pull_request_observation_without_current_intent",
                    });
                };
                observation.validate_against(intent)?;
            }
            PublicationEvent::CompletionRecorded { completion } => {
                if completion != &publication.build_completion(&policy.publication)? {
                    return Err(ProtocolViolation::PublicationContract {
                        code: "publication_completion_not_canonical",
                    });
                }
            }
            PublicationEvent::ConvergenceEvaluated { convergence } => {
                let expected = publication.build_convergence(&policy.publication)?.ok_or(
                    ProtocolViolation::PublicationContract {
                        code: "publication_convergence_not_available",
                    },
                )?;
                if convergence != &expected {
                    return Err(ProtocolViolation::PublicationContract {
                        code: "publication_convergence_not_canonical",
                    });
                }
            }
        }
        Ok(())
    }

    pub(super) fn publication_eligibility_proof(&self) -> Result<ProofRecord, ProtocolViolation> {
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
        let completion = review
            .completion
            .as_deref()
            .ok_or(ProtocolViolation::ReviewContract {
                code: "completion_evaluation_missing",
            })?;
        let authority = review
            .authority
            .as_ref()
            .ok_or(ProtocolViolation::ReviewContract {
                code: "publication_authority_missing",
            })?;
        let eligibility =
            review
                .eligibility
                .as_deref()
                .ok_or(ProtocolViolation::ReviewContract {
                    code: "publication_eligibility_missing",
                })?;
        if !eligibility.is_granted() {
            return Err(ProtocolViolation::ReviewContract {
                code: "publication_eligibility_not_granted",
            });
        }
        let required = self.required_validation_proof()?;
        let review_proof = self.review_completion_proof()?;
        let completion_proof = self.completion_evaluation_proof()?;
        for expected in [&required, &review_proof, &completion_proof] {
            if self.proofs.get(&expected.id) != Some(expected) {
                return Err(ProtocolViolation::ReviewContract {
                    code: "publication_eligibility_parent_proof_missing",
                });
            }
        }
        let mut related_proof_ids = vec![
            review.ancestry.implementation_barrier_proof_id.clone(),
            required.id,
            review_proof.id,
            completion_proof.id,
        ];
        related_proof_ids.sort();
        related_proof_ids.dedup();
        if related_proof_ids.len() != 4 {
            return Err(ProtocolViolation::ReviewContract {
                code: "publication_eligibility_parent_set_invalid",
            });
        }
        let mut related_evidence_ids = vec![
            policy.policy_evidence_id.clone(),
            EvidenceId::new(manifest.manifest_id.as_str()),
            EvidenceId::new(diff_review.review_id.as_str()),
            EvidenceId::new(completion.evaluation_id.as_str()),
            EvidenceId::new(authority.authority_id.as_str()),
            EvidenceId::new(eligibility.eligibility_id.as_str()),
        ];
        related_evidence_ids.sort();
        related_evidence_ids.dedup();
        self.phase7_proof(
            ProofKind::PublicationEligibility,
            Vec::new(),
            related_proof_ids,
            related_evidence_ids,
            &(
                &eligibility.eligibility_id,
                &eligibility.decision_hash,
                &review.ancestry.ancestry_hash,
                &manifest.diff_hash,
            ),
        )
    }

    pub(super) fn publication_completion_proof(&self) -> Result<ProofRecord, ProtocolViolation> {
        let publication =
            self.publication
                .as_ref()
                .ok_or(ProtocolViolation::PublicationContract {
                    code: "publication_state_missing",
                })?;
        let completion =
            publication
                .completion
                .as_ref()
                .ok_or(ProtocolViolation::PublicationContract {
                    code: "publication_completion_missing",
                })?;
        let eligibility_proof = self.publication_eligibility_proof()?;
        if self.proofs.get(&eligibility_proof.id) != Some(&eligibility_proof) {
            return Err(ProtocolViolation::PublicationContract {
                code: "publication_completion_eligibility_proof_missing",
            });
        }
        self.phase7_proof(
            ProofKind::PublicationCompleted,
            vec![publication.publication_node_id.clone()],
            vec![eligibility_proof.id],
            vec![
                EvidenceId::new(completion.commit_observation_id.as_str()),
                EvidenceId::new(completion.push_observation_id.as_str()),
                EvidenceId::new(completion.pull_request_observation_id.as_str()),
                EvidenceId::new(completion.completion_id.as_str()),
            ],
            &(
                &completion.completion_id,
                &completion.completion_hash,
                &completion.commit_oid,
                &completion.head_branch,
                completion.pull_request_number,
                completion.draft,
            ),
        )
    }

    pub(super) fn refresh_publication_step(&mut self) {
        if self.stage() != ProtocolStage::Publication {
            return;
        }
        let step = self
            .publication
            .as_ref()
            .map_or(PublicationStep::Commit, authoritative_publication_step);
        self.position = ProtocolPosition::Publication(step);
    }

    pub(super) fn validate_publication_eligibility_proof(
        &self,
        proof: &ProofRecord,
    ) -> Result<(), ProtocolViolation> {
        self.require_stage_for_proof(proof, ProtocolStage::Review)?;
        if self.review.is_some() {
            let expected = self.publication_eligibility_proof()?;
            if proof != &expected {
                return Err(ProtocolViolation::InvalidProof {
                    proof_id: proof.id.clone(),
                    code: "publication_eligibility_proof_binding_mismatch",
                });
            }
            return Ok(());
        }
        if self.active_node().is_some() || self.has_open_model_call() {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "work_or_reservation_still_active",
            });
        }
        if !self.has_proof_kind_for_current_revision(ProofKind::ImplementationBarrier) {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "implementation_barrier_missing",
            });
        }
        if !self.has_proof_kind_for_current_revision(ProofKind::RequiredValidationPassed) {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "required_validation_proof_missing",
            });
        }
        for kind in [NodeKind::Review, NodeKind::CompletionEvaluation] {
            let required_nodes = self.required_nodes(kind);
            if required_nodes.is_empty()
                || required_nodes
                    .into_iter()
                    .any(|node| !matches!(node.state, NodeState::Succeeded { .. }))
            {
                return Err(ProtocolViolation::InvalidProof {
                    proof_id: proof.id.clone(),
                    code: "review_or_completion_incomplete",
                });
            }
        }
        if proof
            .related_proof_ids
            .iter()
            .all(|proof_id| self.proof_kind(proof_id) != Some(ProofKind::CompletionEvaluated))
        {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "completion_evaluation_proof_missing",
            });
        }
        if self.nodes.values().any(|node| {
            node.required
                && matches!(
                    node.state,
                    NodeState::FailedRecoverable { .. } | NodeState::FailedTerminal { .. }
                )
        }) {
            return Err(ProtocolViolation::InvalidProof {
                proof_id: proof.id.clone(),
                code: "required_failure_unresolved",
            });
        }
        Ok(())
    }

    pub(super) fn authoritative_publication_terminal_result(
        &self,
    ) -> Result<CanonicalResult, ProtocolViolation> {
        let publication =
            self.publication
                .as_ref()
                .ok_or(ProtocolViolation::PublicationContract {
                    code: "publication_state_missing",
                })?;
        if let Some(convergence) = &publication.convergence {
            let failure_revision_id = publication_convergence_failure_revision(convergence);
            let node = self
                .nodes
                .get(&publication.publication_node_id)
                .ok_or_else(|| ProtocolViolation::UnknownNode {
                    node_id: publication.publication_node_id.clone(),
                })?;
            if !matches!(
                &node.state,
                NodeState::FailedTerminal {
                    failure_revision_id: actual,
                } if actual == &failure_revision_id
            ) {
                return Err(ProtocolViolation::PublicationContract {
                    code: "publication_terminal_node_failure_missing",
                });
            }
            let code = match &convergence.reason {
                PublicationConvergenceReasonV1::AttemptsExhausted {
                    operation: PublicationOperationV1::Commit,
                } => "publication_commit_attempts_exhausted",
                PublicationConvergenceReasonV1::AttemptsExhausted {
                    operation: PublicationOperationV1::Push,
                } => "publication_push_attempts_exhausted",
                PublicationConvergenceReasonV1::AttemptsExhausted {
                    operation: PublicationOperationV1::PullRequest,
                } => "publication_pull_request_attempts_exhausted",
                PublicationConvergenceReasonV1::PermanentFailure {
                    operation: PublicationOperationV1::Commit,
                    ..
                } => "publication_commit_permanent_failure",
                PublicationConvergenceReasonV1::PermanentFailure {
                    operation: PublicationOperationV1::Push,
                    ..
                } => "publication_push_permanent_failure",
                PublicationConvergenceReasonV1::PermanentFailure {
                    operation: PublicationOperationV1::PullRequest,
                    ..
                } => "publication_pull_request_permanent_failure",
                PublicationConvergenceReasonV1::RemoteBranchMoved { .. } => {
                    "publication_remote_branch_moved"
                }
            };
            return Ok(CanonicalResult {
                mission: MissionResult::PublicationFailed {
                    failure: FirstFatalBlocker {
                        category: "publication".into(),
                        code: code.into(),
                        node_id: Some(node.id.clone()),
                    },
                },
                process_health: ProcessHealth::Failed { code: code.into() },
                reason_code: code.into(),
                repository_revision: self.repository_revision.clone(),
                remaining_work: self.unresolved_required_nodes().into_iter().collect(),
            });
        }

        let completion =
            publication
                .completion
                .as_ref()
                .ok_or(ProtocolViolation::PublicationContract {
                    code: "publication_terminal_without_completion_or_convergence",
                })?;
        let proof = self.publication_completion_proof()?;
        let node = self
            .nodes
            .get(&publication.publication_node_id)
            .ok_or_else(|| ProtocolViolation::UnknownNode {
                node_id: publication.publication_node_id.clone(),
            })?;
        if !matches!(
            &node.state,
            NodeState::Succeeded { proof_id } if proof_id == &proof.id
        ) || self.proofs.get(&proof.id) != Some(&proof)
        {
            return Err(ProtocolViolation::PublicationContract {
                code: "publication_terminal_completion_proof_missing",
            });
        }
        let review_completion = self
            .review
            .as_ref()
            .and_then(|review| review.completion.as_deref())
            .ok_or(ProtocolViolation::PublicationContract {
                code: "publication_review_completion_missing",
            })?;
        let (mission, reason_code) = match (
            completion.requested_mode,
            review_completion.disposition,
            completion.draft,
        ) {
            (PublicationModeV1::Normal, CompletionDispositionV1::Complete, false) => (
                MissionResult::Succeeded {
                    publication_proof_id: proof.id,
                },
                "publication_succeeded".to_owned(),
            ),
            (
                PublicationModeV1::NormalWithExternalReview,
                CompletionDispositionV1::CompletePendingExternalReview,
                true,
            ) => (
                MissionResult::PartialReviewable {
                    publication_proof_id: proof.id,
                    external_review_reason_code: external_review_reason_code(review_completion)?,
                },
                "publication_pending_external_review".to_owned(),
            ),
            _ => {
                return Err(ProtocolViolation::PublicationContract {
                    code: "publication_terminal_mode_mismatch",
                });
            }
        };
        Ok(CanonicalResult {
            mission,
            process_health: ProcessHealth::Healthy,
            reason_code,
            repository_revision: self.repository_revision.clone(),
            remaining_work: self.unresolved_required_nodes().into_iter().collect(),
        })
    }
}
