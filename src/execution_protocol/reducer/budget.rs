use super::*;

impl ExecutionState {
    pub(super) fn apply_budget_event(
        &mut self,
        event: &BudgetEvent,
    ) -> Result<(), ProtocolViolation> {
        match event {
            BudgetEvent::ModelCallAdmitted { admission } => {
                self.admit_model_call(admission.clone())
            }
            BudgetEvent::ModelCallReserved { call_id } => self.reserve_model_call(call_id),
            BudgetEvent::ProviderDispatchStarted {
                call_id,
                payload_hash,
            } => self.start_provider_dispatch(call_id, payload_hash),
            BudgetEvent::ModelCallReconciled { call_id, result } => {
                self.reconcile_model_call(call_id, result)
            }
        }
    }

    pub(super) fn validate_node_budget(&self, node: &NodeSpec) -> Result<(), ProtocolViolation> {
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
        Ok(())
    }

    pub(super) fn admit_model_call(
        &mut self,
        admission: ModelCallAdmission,
    ) -> Result<(), ProtocolViolation> {
        if self.budgets.model_calls.contains_key(&admission.call_id) {
            return Err(ProtocolViolation::ModelCallLifecycle {
                call_id: admission.call_id,
                code: "call_identity_already_exists",
            });
        }
        let node =
            self.nodes
                .get(&admission.node_id)
                .ok_or_else(|| ProtocolViolation::UnknownNode {
                    node_id: admission.node_id.clone(),
                })?;
        if node.kind == NodeKind::Discovery && self.repository_profile.is_some() {
            let prepared = self.current_discovery_action.as_ref().ok_or(
                ProtocolViolation::DiscoveryContract {
                    code: "discovery_call_without_prepared_action",
                },
            )?;
            if prepared.admission != admission {
                return Err(ProtocolViolation::DiscoveryContract {
                    code: "discovery_call_does_not_match_prepared_admission",
                });
            }
        }
        if node.kind == NodeKind::Planning && self.planning.is_some() {
            let prepared = self.current_planning_action.as_ref().ok_or(
                ProtocolViolation::PlanningContract {
                    code: "planning_call_without_prepared_action",
                },
            )?;
            if prepared.admission != admission {
                return Err(ProtocolViolation::PlanningContract {
                    code: "planning_call_does_not_match_prepared_admission",
                });
            }
        }
        if matches!(
            node.kind,
            NodeKind::Implementation | NodeKind::ValidationRepair
        ) && (self.implementation.is_some() || self.validation.is_some())
        {
            let prepared = self
                .event_log
                .iter()
                .rev()
                .find_map(|stored| match &stored.envelope.payload {
                    DomainEvent::Mutation(MutationEvent::ActionPrepared { prepared })
                        if prepared.admission.call_id == admission.call_id =>
                    {
                        Some(&**prepared)
                    }
                    _ => None,
                })
                .ok_or_else(|| {
                    if node.kind == NodeKind::ValidationRepair {
                        ProtocolViolation::ValidationContract {
                            code: "repair_model_call_without_authoritative_action",
                        }
                    } else {
                        ProtocolViolation::MutationContract {
                            code: "mutation_call_without_prepared_action",
                        }
                    }
                })?;
            if prepared.admission != admission {
                return Err(ProtocolViolation::MutationContract {
                    code: "mutation_call_does_not_match_prepared_admission",
                });
            }
        }
        if matches!(node.kind, NodeKind::Review | NodeKind::CompletionEvaluation)
            && let Some(review) = &self.review
        {
            let prepared = review
                .current_action()
                .ok_or(ProtocolViolation::ReviewContract {
                    code: "review_call_without_prepared_action",
                })?;
            if prepared.admission != admission {
                return Err(ProtocolViolation::ReviewContract {
                    code: "review_call_does_not_match_prepared_admission",
                });
            }
        }
        if !matches!(node.state, NodeState::Active { .. }) || !node.kind.requires_model() {
            return Err(ProtocolViolation::InvalidNodeState {
                node_id: admission.node_id,
                code: "model_call_admission",
            });
        }
        if admission.payload_hash.trim().is_empty() {
            return Err(ProtocolViolation::ModelCallLifecycle {
                call_id: admission.call_id,
                code: "payload_hash_missing",
            });
        }
        if admission.input_tokens > node.budget.max_input_tokens_per_call {
            return Err(ProtocolViolation::BudgetExceeded {
                node_id: Some(node.id.clone()),
                dimension: "input_tokens_per_call",
            });
        }
        if admission.output_tokens > node.budget.max_output_tokens_per_call {
            return Err(ProtocolViolation::BudgetExceeded {
                node_id: Some(node.id.clone()),
                dimension: "output_tokens_per_call",
            });
        }
        if self.has_open_model_call_for_node(&node.id) {
            return Err(ProtocolViolation::ModelCallLifecycle {
                call_id: admission.call_id,
                code: "node_already_has_open_call",
            });
        }
        self.ensure_model_call_capacity(node, &admission)?;
        self.budgets.model_calls.insert(
            admission.call_id.clone(),
            ModelCallRecord {
                admission,
                state: ModelCallState::Admitted,
            },
        );
        Ok(())
    }

    pub(super) fn reserve_model_call(
        &mut self,
        call_id: &ModelCallId,
    ) -> Result<(), ProtocolViolation> {
        let record = self
            .budgets
            .model_calls
            .get(call_id)
            .ok_or_else(|| ProtocolViolation::ModelCallLifecycle {
                call_id: call_id.clone(),
                code: "reservation_without_admission",
            })?
            .clone();
        if record.state != ModelCallState::Admitted {
            return Err(ProtocolViolation::ModelCallLifecycle {
                call_id: call_id.clone(),
                code: "reservation_not_admitted",
            });
        }
        let node = self.nodes.get(&record.admission.node_id).ok_or_else(|| {
            ProtocolViolation::UnknownNode {
                node_id: record.admission.node_id.clone(),
            }
        })?;
        if !matches!(node.state, NodeState::Active { .. }) {
            return Err(ProtocolViolation::InvalidNodeState {
                node_id: node.id.clone(),
                code: "reservation_owner_not_active",
            });
        }
        self.ensure_model_call_capacity(node, &record.admission)?;
        let node = self
            .nodes
            .get_mut(&record.admission.node_id)
            .expect("reservation node was checked");
        reserve_usage(&mut node.usage, &record.admission);
        reserve_usage(&mut self.budgets.mission_usage, &record.admission);
        self.budgets
            .model_calls
            .get_mut(call_id)
            .expect("model call was checked")
            .state = ModelCallState::Reserved;
        Ok(())
    }

    pub(super) fn start_provider_dispatch(
        &mut self,
        call_id: &ModelCallId,
        payload_hash: &str,
    ) -> Result<(), ProtocolViolation> {
        if let Some(prepared) = &self.current_discovery_action
            && &prepared.admission.call_id == call_id
            && (prepared.envelope.payload_identity != payload_hash
                || prepared.admission.payload_hash != payload_hash)
        {
            return Err(ProtocolViolation::DiscoveryContract {
                code: "serialized_discovery_payload_mismatch",
            });
        }
        if let Some(prepared) = &self.current_planning_action
            && &prepared.admission.call_id == call_id
            && (prepared.envelope.payload_identity != payload_hash
                || prepared.admission.payload_hash != payload_hash)
        {
            return Err(ProtocolViolation::PlanningContract {
                code: "serialized_planning_payload_mismatch",
            });
        }
        let mutation_action =
            self.event_log
                .iter()
                .rev()
                .find_map(|stored| match &stored.envelope.payload {
                    DomainEvent::Mutation(MutationEvent::ActionPrepared { prepared })
                        if &prepared.admission.call_id == call_id =>
                    {
                        Some((**prepared).clone())
                    }
                    _ => None,
                });
        if let Some(prepared) = &mutation_action
            && (prepared.provider_request.payload_hash()? != payload_hash
                || prepared.admission.payload_hash != payload_hash
                || prepared.provider_request.call_id != *call_id)
        {
            return Err(ProtocolViolation::MutationContract {
                code: "serialized_mutation_payload_mismatch",
            });
        }
        if let Some(prepared) = self
            .review
            .as_ref()
            .and_then(ReviewStateV1::current_action)
            .filter(|prepared| &prepared.admission.call_id == call_id)
            && (prepared.envelope.payload_identity != payload_hash
                || prepared.admission.payload_hash != payload_hash
                || &prepared.envelope.call_id != call_id)
        {
            return Err(ProtocolViolation::ReviewContract {
                code: "serialized_review_payload_mismatch",
            });
        }
        let record = self.budgets.model_calls.get_mut(call_id).ok_or_else(|| {
            ProtocolViolation::ModelCallLifecycle {
                call_id: call_id.clone(),
                code: "dispatch_without_reservation",
            }
        })?;
        if record.state != ModelCallState::Reserved {
            return Err(ProtocolViolation::ModelCallLifecycle {
                call_id: call_id.clone(),
                code: "dispatch_not_reserved",
            });
        }
        if record.admission.payload_hash != payload_hash {
            return Err(ProtocolViolation::ModelCallLifecycle {
                call_id: call_id.clone(),
                code: "dispatch_payload_hash_mismatch",
            });
        }
        record.state = ModelCallState::Dispatched;
        Ok(())
    }

    pub(super) fn reconcile_model_call(
        &mut self,
        call_id: &ModelCallId,
        result: &ModelCallReconciliation,
    ) -> Result<(), ProtocolViolation> {
        let record = self
            .budgets
            .model_calls
            .get(call_id)
            .ok_or_else(|| ProtocolViolation::ModelCallLifecycle {
                call_id: call_id.clone(),
                code: "reconciliation_without_admission",
            })?
            .clone();
        if !record.state.owns_reservation() {
            return Err(ProtocolViolation::ModelCallLifecycle {
                call_id: call_id.clone(),
                code: "reservation_already_reconciled",
            });
        }
        match result {
            ModelCallReconciliation::Consumed {
                actual_cost_micros,
                duration_ms,
            } => {
                if record.state != ModelCallState::Dispatched {
                    return Err(ProtocolViolation::ModelCallLifecycle {
                        call_id: call_id.clone(),
                        code: "consumed_call_was_not_dispatched",
                    });
                }
                if *actual_cost_micros > record.admission.reserved_cost_micros
                    || *duration_ms > record.admission.duration_allowance_ms
                {
                    return Err(ProtocolViolation::ModelCallLifecycle {
                        call_id: call_id.clone(),
                        code: "actual_usage_exceeds_reservation",
                    });
                }
                let mutation_attempt = self.event_log.iter().rev().find_map(|stored| {
                    let DomainEvent::Mutation(MutationEvent::ActionPrepared { prepared }) =
                        &stored.envelope.payload
                    else {
                        return None;
                    };
                    (prepared.admission.call_id == *call_id).then(|| {
                        (
                            prepared.policy.node_id.clone(),
                            prepared.policy.attempt_id.clone(),
                        )
                    })
                });
                if let Some((_, attempt_id)) = &mutation_attempt
                    && self.budgets.model_calls.values().any(|existing| {
                        matches!(existing.state, ModelCallState::ReconciledConsumed { .. })
                            && self.event_log.iter().any(|stored| {
                                matches!(
                                    &stored.envelope.payload,
                                    DomainEvent::Mutation(MutationEvent::ActionPrepared { prepared })
                                        if prepared.admission.call_id
                                            == existing.admission.call_id
                                            && prepared.policy.attempt_id == *attempt_id
                                )
                            })
                    })
                {
                    return Err(ProtocolViolation::ModelCallLifecycle {
                        call_id: call_id.clone(),
                        code: "mutation_attempt_already_consumed",
                    });
                }
                if let Some((node_id, _)) = &mutation_attempt {
                    let node =
                        self.nodes
                            .get(node_id)
                            .ok_or_else(|| ProtocolViolation::UnknownNode {
                                node_id: node_id.clone(),
                            })?;
                    if node.usage.mutation_attempts.saturating_add(1)
                        > node.budget.max_mutation_attempts
                    {
                        return Err(ProtocolViolation::BudgetExceeded {
                            node_id: Some(node_id.clone()),
                            dimension: "mutation_attempts",
                        });
                    }
                }
                let node = self
                    .nodes
                    .get_mut(&record.admission.node_id)
                    .expect("reservation owner exists");
                consume_usage(
                    &mut node.usage,
                    &record.admission,
                    *actual_cost_micros,
                    *duration_ms,
                );
                consume_usage(
                    &mut self.budgets.mission_usage,
                    &record.admission,
                    *actual_cost_micros,
                    *duration_ms,
                );
                self.budgets
                    .model_calls
                    .get_mut(call_id)
                    .expect("model call exists")
                    .state = ModelCallState::ReconciledConsumed {
                    actual_cost_micros: *actual_cost_micros,
                    duration_ms: *duration_ms,
                };
                if let Some((node_id, _)) = mutation_attempt {
                    let usage = &mut self
                        .nodes
                        .get_mut(&node_id)
                        .expect("mutation budget owner was checked")
                        .usage;
                    usage.mutation_attempts = usage.mutation_attempts.saturating_add(1);
                    self.budgets.mission_usage.mutation_attempts = self
                        .budgets
                        .mission_usage
                        .mutation_attempts
                        .saturating_add(1);
                }
            }
            ModelCallReconciliation::ReleasedUncontacted => {
                let node = self
                    .nodes
                    .get_mut(&record.admission.node_id)
                    .expect("reservation owner exists");
                release_usage(&mut node.usage, &record.admission);
                release_usage(&mut self.budgets.mission_usage, &record.admission);
                self.budgets
                    .model_calls
                    .get_mut(call_id)
                    .expect("model call exists")
                    .state = ModelCallState::ReconciledReleased;
            }
        }
        Ok(())
    }

    pub(super) fn ensure_model_call_capacity(
        &self,
        node: &ExecutionNode,
        admission: &ModelCallAdmission,
    ) -> Result<(), ProtocolViolation> {
        ensure_usage_capacity(&node.usage, &node.budget, admission, Some(node.id.clone()))?;
        if self
            .budgets
            .mission_usage
            .model_calls_consumed
            .saturating_add(self.budgets.mission_usage.model_calls_reserved)
            .saturating_add(1)
            > self.mission_budget.max_model_calls
        {
            return Err(ProtocolViolation::BudgetExceeded {
                node_id: None,
                dimension: "model_calls",
            });
        }
        if self
            .budgets
            .mission_usage
            .cost_micros_consumed
            .saturating_add(self.budgets.mission_usage.cost_micros_reserved)
            .saturating_add(admission.reserved_cost_micros)
            > self.mission_budget.max_cost_micros
        {
            return Err(ProtocolViolation::BudgetExceeded {
                node_id: None,
                dimension: "cost_micros",
            });
        }
        if self
            .budgets
            .mission_usage
            .duration_ms_consumed
            .saturating_add(self.budgets.mission_usage.duration_ms_reserved)
            .saturating_add(admission.duration_allowance_ms)
            > self.mission_budget.max_duration_ms
        {
            return Err(ProtocolViolation::BudgetExceeded {
                node_id: None,
                dimension: "duration_ms",
            });
        }
        Ok(())
    }

    pub(super) fn has_open_model_call(&self) -> bool {
        self.budgets.model_calls.values().any(|record| {
            matches!(
                record.state,
                ModelCallState::Admitted | ModelCallState::Reserved | ModelCallState::Dispatched
            )
        })
    }

    pub(super) fn has_open_model_call_for_node(&self, node_id: &NodeId) -> bool {
        self.budgets.model_calls.values().any(|record| {
            &record.admission.node_id == node_id
                && matches!(
                    record.state,
                    ModelCallState::Admitted
                        | ModelCallState::Reserved
                        | ModelCallState::Dispatched
                )
        })
    }

    pub(super) fn validate_budget_invariants(&self) -> Result<(), ProtocolViolation> {
        let mut open_calls_by_node = BTreeMap::<NodeId, usize>::new();
        for (call_id, record) in &self.budgets.model_calls {
            if call_id != &record.admission.call_id {
                return Err(ProtocolViolation::Invariant {
                    code: "model_call_map_key_identity_mismatch",
                    detail: format!("model call map key `{call_id}` does not match its record"),
                });
            }
            let node = self.nodes.get(&record.admission.node_id).ok_or_else(|| {
                ProtocolViolation::UnknownNode {
                    node_id: record.admission.node_id.clone(),
                }
            })?;
            if !node.kind.requires_model() {
                return Err(ProtocolViolation::ModelCallLifecycle {
                    call_id: call_id.clone(),
                    code: "model_call_owned_by_deterministic_node",
                });
            }
            if record.admission.payload_hash.trim().is_empty() {
                return Err(ProtocolViolation::ModelCallLifecycle {
                    call_id: call_id.clone(),
                    code: "payload_hash_missing",
                });
            }
            if record.admission.input_tokens > node.budget.max_input_tokens_per_call {
                return Err(ProtocolViolation::BudgetExceeded {
                    node_id: Some(node.id.clone()),
                    dimension: "input_tokens_per_call",
                });
            }
            if record.admission.output_tokens > node.budget.max_output_tokens_per_call {
                return Err(ProtocolViolation::BudgetExceeded {
                    node_id: Some(node.id.clone()),
                    dimension: "output_tokens_per_call",
                });
            }
            if matches!(
                record.state,
                ModelCallState::Admitted | ModelCallState::Reserved | ModelCallState::Dispatched
            ) {
                if !matches!(node.state, NodeState::Active { .. }) {
                    return Err(ProtocolViolation::ModelCallLifecycle {
                        call_id: call_id.clone(),
                        code: "open_call_owner_is_not_active",
                    });
                }
                let open_count = open_calls_by_node.entry(node.id.clone()).or_default();
                *open_count = open_count.saturating_add(1);
                if *open_count > 1 {
                    return Err(ProtocolViolation::ModelCallLifecycle {
                        call_id: call_id.clone(),
                        code: "node_has_multiple_open_calls",
                    });
                }
            }
            if let ModelCallState::ReconciledConsumed {
                actual_cost_micros,
                duration_ms,
            } = record.state
                && (actual_cost_micros > record.admission.reserved_cost_micros
                    || duration_ms > record.admission.duration_allowance_ms)
            {
                return Err(ProtocolViolation::ModelCallLifecycle {
                    call_id: call_id.clone(),
                    code: "actual_usage_exceeds_reservation",
                });
            }
        }
        let mut computed_node_usage = self
            .nodes
            .keys()
            .map(|node_id| (node_id.clone(), BudgetUsage::default()))
            .collect::<BTreeMap<_, _>>();
        let mut computed_mission_usage = BudgetUsage::default();
        for record in self.budgets.model_calls.values() {
            let usage = computed_node_usage
                .get_mut(&record.admission.node_id)
                .ok_or_else(|| ProtocolViolation::UnknownNode {
                    node_id: record.admission.node_id.clone(),
                })?;
            match record.state {
                ModelCallState::Admitted | ModelCallState::ReconciledReleased => {}
                ModelCallState::Reserved | ModelCallState::Dispatched => {
                    reserve_usage(usage, &record.admission);
                    reserve_usage(&mut computed_mission_usage, &record.admission);
                }
                ModelCallState::ReconciledConsumed {
                    actual_cost_micros,
                    duration_ms,
                } => {
                    usage.model_calls_consumed = usage.model_calls_consumed.saturating_add(1);
                    usage.cost_micros_consumed = usage
                        .cost_micros_consumed
                        .saturating_add(actual_cost_micros);
                    usage.duration_ms_consumed =
                        usage.duration_ms_consumed.saturating_add(duration_ms);
                    computed_mission_usage.model_calls_consumed = computed_mission_usage
                        .model_calls_consumed
                        .saturating_add(1);
                    computed_mission_usage.cost_micros_consumed = computed_mission_usage
                        .cost_micros_consumed
                        .saturating_add(actual_cost_micros);
                    computed_mission_usage.duration_ms_consumed = computed_mission_usage
                        .duration_ms_consumed
                        .saturating_add(duration_ms);
                }
            }
        }
        let mutation_calls = self
            .event_log
            .iter()
            .filter_map(|stored| match &stored.envelope.payload {
                DomainEvent::Mutation(MutationEvent::ActionPrepared { prepared }) => Some((
                    prepared.admission.call_id.clone(),
                    (
                        prepared.policy.node_id.clone(),
                        prepared.policy.attempt_id.clone(),
                    ),
                )),
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        let mut consumed_mutation_attempts = BTreeSet::new();
        for (call_id, (node_id, attempt_id)) in &mutation_calls {
            if !self.budgets.model_calls.get(call_id).is_some_and(|record| {
                matches!(record.state, ModelCallState::ReconciledConsumed { .. })
            }) {
                continue;
            }
            if !consumed_mutation_attempts.insert(attempt_id.clone()) {
                return Err(ProtocolViolation::Invariant {
                    code: "mutation_attempt_has_multiple_consumed_calls",
                    detail: format!(
                        "mutation attempt `{}` was consumed more than once",
                        attempt_id.as_str()
                    ),
                });
            }
            let usage = computed_node_usage.get_mut(node_id).ok_or_else(|| {
                ProtocolViolation::UnknownNode {
                    node_id: node_id.clone(),
                }
            })?;
            usage.mutation_attempts = usage.mutation_attempts.saturating_add(1);
            computed_mission_usage.mutation_attempts =
                computed_mission_usage.mutation_attempts.saturating_add(1);
        }
        for stored in &self.event_log {
            if let DomainEvent::Implementation(ImplementationEvent::TargetContextSuperseded {
                supersession,
            }) = &stored.envelope.payload
            {
                let usage = computed_node_usage
                    .get_mut(&supersession.node_id)
                    .ok_or_else(|| ProtocolViolation::UnknownNode {
                        node_id: supersession.node_id.clone(),
                    })?;
                usage.context_rebuilds = usage.context_rebuilds.saturating_add(1);
                computed_mission_usage.context_rebuilds =
                    computed_mission_usage.context_rebuilds.saturating_add(1);
            }
        }
        for node in self.nodes.values() {
            let computed = computed_node_usage.get(&node.id).expect("usage exists");
            if node.usage.model_calls_reserved != computed.model_calls_reserved
                || node.usage.model_calls_consumed != computed.model_calls_consumed
                || node.usage.cost_micros_reserved != computed.cost_micros_reserved
                || node.usage.cost_micros_consumed != computed.cost_micros_consumed
                || node.usage.duration_ms_reserved != computed.duration_ms_reserved
                || node.usage.duration_ms_consumed != computed.duration_ms_consumed
                || node.usage.mutation_attempts != computed.mutation_attempts
                || node.usage.context_rebuilds != computed.context_rebuilds
            {
                return Err(ProtocolViolation::Invariant {
                    code: "node_budget_usage_does_not_match_calls",
                    detail: format!("node `{}` accounting diverged", node.id),
                });
            }
            validate_usage_limits(&node.usage, &node.budget, Some(node.id.clone()))?;
            if node.usage.mutation_attempts > node.budget.max_mutation_attempts {
                return Err(ProtocolViolation::BudgetExceeded {
                    node_id: Some(node.id.clone()),
                    dimension: "mutation_attempts",
                });
            }
            if node.usage.context_rebuilds > node.budget.max_context_rebuilds {
                return Err(ProtocolViolation::BudgetExceeded {
                    node_id: Some(node.id.clone()),
                    dimension: "context_rebuilds",
                });
            }
        }
        if self.budgets.mission_usage.model_calls_reserved
            != computed_mission_usage.model_calls_reserved
            || self.budgets.mission_usage.model_calls_consumed
                != computed_mission_usage.model_calls_consumed
            || self.budgets.mission_usage.cost_micros_reserved
                != computed_mission_usage.cost_micros_reserved
            || self.budgets.mission_usage.cost_micros_consumed
                != computed_mission_usage.cost_micros_consumed
            || self.budgets.mission_usage.duration_ms_reserved
                != computed_mission_usage.duration_ms_reserved
            || self.budgets.mission_usage.duration_ms_consumed
                != computed_mission_usage.duration_ms_consumed
            || self.budgets.mission_usage.mutation_attempts
                != computed_mission_usage.mutation_attempts
            || self.budgets.mission_usage.context_rebuilds
                != computed_mission_usage.context_rebuilds
        {
            return Err(ProtocolViolation::Invariant {
                code: "mission_budget_usage_does_not_match_calls",
                detail: "mission accounting diverged".into(),
            });
        }
        validate_mission_usage_limits(&self.budgets.mission_usage, &self.mission_budget)?;
        Ok(())
    }
}
