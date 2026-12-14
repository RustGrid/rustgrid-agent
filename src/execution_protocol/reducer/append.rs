use super::*;

impl ExecutionState {
    pub(crate) fn append_event(
        &mut self,
        event: ProtocolEventEnvelope,
    ) -> Result<AppendOutcome, ProtocolViolation> {
        self.require_trusted_bootstrap()?;
        self.validate_invariants()?;
        let canonical_hash = event.canonical_hash()?;
        if let Some(existing_hash) = self.event_payload_hashes.get(&event.event_id) {
            if existing_hash == &canonical_hash {
                let stored = self
                    .event_log
                    .iter()
                    .find(|stored| stored.envelope.event_id == event.event_id)
                    .ok_or_else(|| ProtocolViolation::Invariant {
                        code: "event_index_missing_stored_event",
                        detail: format!("event `{}` is indexed but not stored", event.event_id),
                    });
                let original_revision =
                    stored?.envelope.aggregate_revision_before.saturating_add(1);
                return Ok(AppendOutcome::IdempotentReplay {
                    revision: original_revision,
                });
            }
            return Err(ProtocolViolation::EventIdentityConflict {
                event_id: event.event_id,
            });
        }

        self.validate_event_envelope(&event)?;
        if self.terminal.is_some() {
            return Err(ProtocolViolation::TerminalImmutable);
        }
        if self.implementation.is_some()
            && self.stage() == ProtocolStage::Implementation
            && let Some(expected) = self.authoritative_mutation_terminal_result()?
            && !matches!(
                &event.payload,
                DomainEvent::Terminal(TerminalEvent::CanonicalResultRecorded { result })
                    if result == &expected
            )
        {
            return Err(ProtocolViolation::MutationContract {
                code: "mutation_terminal_progress_frozen",
            });
        }
        if self.validation.is_some() && self.stage() == ProtocolStage::Repair {
            if let Some(node) = self
                .active_node()
                .filter(|node| node.kind == NodeKind::ValidationRepair)
                && let Ok(failure_revision_id) = self.mutation_terminal_failure_revision(&node.id)
                && !matches!(
                    &event.payload,
                    DomainEvent::Graph(GraphEvent::NodeFailed {
                        node_id,
                        failure_revision_id: actual,
                        terminal: true,
                    }) if node_id == &node.id && actual == failure_revision_id
                )
            {
                return Err(ProtocolViolation::ValidationContract {
                    code: "repair_mutation_terminal_progress_frozen",
                });
            } else if let Some(expected) = self.authoritative_repair_mutation_terminal_result()?
                && !matches!(
                    &event.payload,
                    DomainEvent::Terminal(TerminalEvent::CanonicalResultRecorded { result })
                        if result == &expected
                )
            {
                return Err(ProtocolViolation::ValidationContract {
                    code: "repair_mutation_terminal_progress_frozen",
                });
            }
        }
        if self
            .validation
            .as_ref()
            .is_some_and(|validation| validation.convergence.is_some())
            && matches!(
                self.stage(),
                ProtocolStage::Validation | ProtocolStage::Repair
            )
        {
            let convergence = self
                .validation
                .as_ref()
                .and_then(|validation| validation.convergence.as_ref())
                .expect("validation convergence was checked");
            let exact_node_failure = self.active_node().is_some_and(|node| {
                matches!(
                    &event.payload,
                    DomainEvent::Graph(GraphEvent::NodeFailed {
                        node_id,
                        failure_revision_id,
                        terminal: true,
                    }) if node_id == &node.id
                        && failure_revision_id == &convergence.failure_revision_id
                )
            });
            let expected = self.authoritative_validation_terminal_result()?;
            let exact_terminal = matches!(
                &event.payload,
                DomainEvent::Terminal(TerminalEvent::CanonicalResultRecorded { result })
                    if result == &expected
            );
            if !exact_node_failure && !exact_terminal {
                return Err(ProtocolViolation::ValidationContract {
                    code: "validation_terminal_progress_frozen",
                });
            }
        }
        if self
            .review
            .as_ref()
            .is_some_and(|review| review.convergence.is_some())
            && self.stage() == ProtocolStage::Review
        {
            let convergence = self
                .review
                .as_ref()
                .and_then(|review| review.convergence.as_ref())
                .expect("review convergence was checked");
            let failure_revision_id = review_convergence_failure_revision(convergence);
            let exact_node_failure = self.active_node().is_some_and(|node| {
                matches!(
                    &event.payload,
                    DomainEvent::Graph(GraphEvent::NodeFailed {
                        node_id,
                        failure_revision_id: actual,
                        terminal: true,
                    }) if node_id == &node.id && actual == &failure_revision_id
                )
            });
            let exact_terminal = if self.active_node().is_none() {
                let expected = self.authoritative_review_terminal_result()?;
                matches!(
                    &event.payload,
                    DomainEvent::Terminal(TerminalEvent::CanonicalResultRecorded { result })
                        if result == &expected
                )
            } else {
                false
            };
            if !exact_node_failure && !exact_terminal {
                return Err(ProtocolViolation::ReviewContract {
                    code: "review_terminal_progress_frozen",
                });
            }
        }
        if self
            .publication
            .as_ref()
            .is_some_and(|publication| publication.convergence.is_some())
            && self.stage() == ProtocolStage::Publication
        {
            let convergence = self
                .publication
                .as_ref()
                .and_then(|publication| publication.convergence.as_ref())
                .expect("publication convergence was checked");
            let failure_revision_id = publication_convergence_failure_revision(convergence);
            let exact_node_failure = self.active_node().is_some_and(|node| {
                matches!(
                    &event.payload,
                    DomainEvent::Graph(GraphEvent::NodeFailed {
                        node_id,
                        failure_revision_id: actual,
                        terminal: true,
                    }) if node_id == &node.id && actual == &failure_revision_id
                )
            });
            let exact_terminal = if self.active_node().is_none() {
                let expected = self.authoritative_publication_terminal_result()?;
                matches!(
                    &event.payload,
                    DomainEvent::Terminal(TerminalEvent::CanonicalResultRecorded { result })
                        if result == &expected
                )
            } else {
                false
            };
            if !exact_node_failure && !exact_terminal {
                return Err(ProtocolViolation::PublicationContract {
                    code: "publication_terminal_progress_frozen",
                });
            }
        }
        self.validate_pending_repair_handoff_event(&event.payload)?;

        let mut next = self.clone();
        next.apply_payload(&event.payload)?;
        next.aggregate_revision = next.aggregate_revision.saturating_add(1);
        next.event_payload_hashes
            .insert(event.event_id.clone(), canonical_hash.clone());
        next.event_log.push(StoredProtocolEvent {
            envelope: event,
            payload_hash: canonical_hash,
        });
        next.validate_invariants()?;
        let revision = next.aggregate_revision;
        *self = next;
        Ok(AppendOutcome::Applied { revision })
    }
}
