//! Goal control surface: contract lifecycle, leases and admission.

use super::*;
use mink::runtime::ext::{InternalTurnRequest, PreparedInternalTurn, TurnPermit};
use mink::runtime::{TurnId, TurnStatus};

impl GoalEngine {
    pub fn verifier_ids(&self) -> Vec<String> {
        self.goal_driver
            .verifiers
            .iter()
            .map(|v| v.id().to_string())
            .collect()
    }
    pub fn snapshot(&self) -> Option<GoalSnapshot> {
        self.goal_store.snapshot()
    }
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Option<GoalSnapshot>> {
        self.goal_store.subscribe()
    }
    /// Save a host-prepared contract, still requiring explicit confirmation.
    pub fn draft(&self, spec: GoalSpec, duration_secs: u64) -> RuntimeResult<GoalDraftSnapshot> {
        self.draft_goal_inner(spec, duration_secs, true)
    }
    /// Save a request awaiting model decomposition; not confirmable yet.
    pub fn request_draft(
        &self,
        spec: GoalSpec,
        duration_secs: u64,
    ) -> RuntimeResult<GoalDraftSnapshot> {
        self.draft_goal_inner(spec, duration_secs, false)
    }
    pub fn draft_snapshot(&self) -> Option<GoalDraftSnapshot> {
        self.goal_draft_snapshot()
    }
    pub fn cancel_draft(&self, id: &str, revision: u64) -> RuntimeResult<GoalSnapshot> {
        self.goal_control(id, revision, GoalTransition::CancelDraft, true)
    }
    pub fn confirm(&self, id: &str, revision: u64) -> RuntimeResult<GoalSnapshot> {
        self.confirm_goal_inner(id, revision, None)
    }
    pub fn confirm_and_start(
        &self,
        id: &str,
        revision: u64,
        lease: Box<dyn GoalRunLease>,
    ) -> RuntimeResult<GoalSnapshot> {
        self.confirm_goal_inner(id, revision, Some(lease))
    }
    /// Read-only exploration and proposal generation; no activation occurs.
    pub async fn generate_draft(&self, feedback: &str) -> RuntimeResult<GoalDraftSnapshot> {
        let current = self
            .draft_snapshot()
            .ok_or_else(|| RuntimeError::Command("no goal draft".into()))?;
        self.generate_draft_at(&current.id, current.revision, feedback)
            .await
    }
    /// Refine exactly the draft version the host displayed, rejecting stale requests.
    pub async fn generate_draft_at(
        &self,
        id: &str,
        revision: u64,
        feedback: &str,
    ) -> RuntimeResult<GoalDraftSnapshot> {
        self.generate_draft_at_with_timeout(id, revision, feedback, None)
            .await
    }
    /// Cancel this draft's turn at the host deadline and await its exit before returning.
    pub async fn generate_draft_at_with_timeout(
        &self,
        id: &str,
        revision: u64,
        feedback: &str,
        timeout: Option<std::time::Duration>,
    ) -> RuntimeResult<GoalDraftSnapshot> {
        self.generate_goal_draft_at_with_timeout_inner(id, revision, feedback, timeout)
            .await
    }
    pub fn pause(&self, id: &str, revision: u64) -> RuntimeResult<GoalSnapshot> {
        self.goal_control(id, revision, GoalTransition::Pause, true)
    }
    pub fn cancel(&self, id: &str, revision: u64) -> RuntimeResult<GoalSnapshot> {
        self.goal_control(id, revision, GoalTransition::Cancel, true)
    }
    pub fn resume(&self, id: &str, revision: u64) -> RuntimeResult<GoalSnapshot> {
        self.resume_goal_inner(id, revision, None)
    }
    /// Resume a goal and hand its run a host-managed capacity lease.
    pub fn resume_and_start(
        &self,
        id: &str,
        revision: u64,
        lease: Box<dyn GoalRunLease>,
    ) -> RuntimeResult<GoalSnapshot> {
        self.resume_goal_inner(id, revision, Some(lease))
    }
    pub fn update_limits(
        &self,
        id: &str,
        revision: u64,
        limits: GoalLimits,
    ) -> RuntimeResult<GoalSnapshot> {
        limits.validate().map_err(command_error)?;
        self.goal_control(id, revision, GoalTransition::UpdateLimits { limits }, false)
    }
    /// Explicit host reconciliation after investigating an unknown side effect.
    /// Does not synthesize tool results or automatically resume execution.
    pub fn reconcile_effects(
        &self,
        id: &str,
        revision: u64,
        evidence: String,
    ) -> RuntimeResult<GoalSnapshot> {
        self.goal_control(
            id,
            revision,
            GoalTransition::ReconcileEffects { evidence },
            false,
        )
    }
    pub fn clear(&self, id: &str, revision: u64) -> RuntimeResult<GoalSnapshot> {
        self.goal_control(id, revision, GoalTransition::Clear, false)
    }
    pub fn approve(
        &self,
        id: &str,
        revision: u64,
        evidence: Vec<String>,
    ) -> RuntimeResult<GoalSnapshot> {
        self.approve_goal_inner(id, revision, evidence)
    }
    pub async fn approve_async(
        &self,
        id: &str,
        revision: u64,
        evidence: Vec<String>,
    ) -> RuntimeResult<GoalSnapshot> {
        self.approve_goal_async_inner(id, revision, evidence).await
    }
    /// Watch whether a goal turn is currently executing.
    pub fn subscribe_turns(&self) -> tokio::sync::watch::Receiver<bool> {
        self.goal_driver.turn_active.subscribe()
    }
    pub fn is_turn_active(&self) -> bool {
        *self.goal_driver.turn_active.borrow()
    }
    pub fn is_running(&self) -> bool {
        self.goal_driver.is_active()
    }
    /// Enable goal scheduling. Rust starts with scheduling disabled.
    ///
    /// Arming a driver never starts a run. Hosts that account for execution
    /// capacity start runs through [`Self::confirm_and_start`] /
    /// [`Self::resume_and_start`], so every run they start carries its
    /// lease; lifecycle hosts without a capacity ledger use
    /// [`Self::start_driver_and_run`] to pick up a restored `active` goal.
    pub fn start_driver(&self) -> RuntimeResult<()> {
        self.start_goal_driver_inner()
    }
    /// Enable scheduling and start a run for the current `active` goal.
    ///
    /// Call after UI subscriptions and input wiring. This is the lifecycle
    /// host's entry: it arms the driver and, if a goal was restored as
    /// `active`, starts exactly one run for it. Hosts that own execution
    /// capacity must not use this: their runs are started by
    /// [`Self::confirm_and_start`] / [`Self::resume_and_start`].
    pub fn start_driver_and_run(&self) -> RuntimeResult<()> {
        self.start_driver()?;
        self.schedule_goal()
    }
    pub fn run_if_active(&self) -> RuntimeResult<()> {
        self.schedule_goal()
    }
    pub async fn wait(&self) -> RuntimeResult<GoalOutcome> {
        self.wait_goal().await
    }

    pub(crate) fn goal_snapshot(&self) -> Option<GoalSnapshot> {
        self.goal_store.snapshot()
    }
    pub(crate) fn subscribe_goal(&self) -> tokio::sync::watch::Receiver<Option<GoalSnapshot>> {
        self.goal_store.subscribe()
    }
    pub(crate) fn ensure_goal_control_open(&self) -> RuntimeResult<()> {
        if self.handle.ext().is_closed() {
            return Err(RuntimeError::Closed);
        }
        self.handle
            .ext()
            .check_persistence_fault()
            .map_err(|e| RuntimeError::Command(format!("{e:#}")))
    }
    pub(crate) fn begin_goal_verification(
        &self,
        id: &str,
        revision: u64,
    ) -> RuntimeResult<TurnPermit> {
        self.handle
            .ext()
            .acquire_turn_permit_when(Some("goal-verification"), || {
                if !self.goal_snapshot().is_some_and(|g| {
                    g.id == id && g.revision == revision && g.status == GoalStatus::Active
                }) {
                    return Err(RuntimeError::Command("goal acceptance superseded".into()));
                }
                Ok(())
            })
    }
    fn draft_goal_inner(
        &self,
        mut spec: GoalSpec,
        duration_secs: u64,
        ready: bool,
    ) -> RuntimeResult<GoalDraftSnapshot> {
        let goal = self.handle.ext().with_admission_lock(|| {
            let _gate = self.goal_driver.lock_transition();
            self.ensure_goal_activation_allowed()?;
            self.ensure_goal_driver_idle()?;
            if let Some(active_turn_id) = self.handle.ext().active_turn_id() {
                return Err(RuntimeError::Busy { active_turn_id });
            }
            if !self.handle.ext().has_reachable_tool("GoalRead") {
                return Err(RuntimeError::Configuration(
                    "goal requires GoalRead in the resolved tool surface".into(),
                ));
            }
            if spec.checker_id.is_none() && self.goal_driver.verifiers.len() == 1 {
                spec.checker_id = Some(self.goal_driver.verifiers[0].id().into());
            }
            if spec.checker_id.is_none()
                && self.goal_driver.verifiers.len() > 1
                && !matches!(spec.acceptance, GoalAcceptance::Verifier { .. })
            {
                return Err(RuntimeError::Configuration(
                    "select a checker_id when multiple goal checkers are registered".into(),
                ));
            }
            let environment = goal_environment_from_parts(
                &self.handle.session_info().cwd,
                &self.handle.ext().tool_surface_fingerprint(),
            );
            if ready {
                self.goal_store.draft(spec, environment, duration_secs)
            } else {
                self.goal_store
                    .draft_pending(spec, environment, duration_secs)
            }
            .map_err(command_error)
        })?;
        self.announce_goal(&goal);
        Ok(goal)
    }
    pub(crate) fn goal_draft_snapshot(&self) -> Option<GoalDraftSnapshot> {
        self.goal_snapshot()
            .filter(|g| g.status == GoalStatus::Draft)
    }
    fn confirm_goal_inner(
        &self,
        id: &str,
        revision: u64,
        lease: Option<Box<dyn GoalRunLease>>,
    ) -> RuntimeResult<GoalSnapshot> {
        let has_lease = lease.is_some();
        let (goal, reserved) = self.handle.ext().with_admission_lock(|| {
            let _gate = self.goal_driver.lock_transition();
            self.ensure_goal_activation_allowed()?;
            self.ensure_goal_submission_available()?;
            if has_lease {
                self.ensure_host_activation_ready()?;
            } else if self.goal_driver.lock_control().enabled {
                self.ensure_goal_executor_available()?;
            }
            self.ensure_goal_driver_idle()?;
            if let Some(active_turn_id) = self.handle.ext().active_turn_id() {
                return Err(RuntimeError::Busy { active_turn_id });
            }
            if !self.handle.ext().has_reachable_tool("GoalRead") {
                return Err(RuntimeError::Configuration(
                    "goal requires GoalRead in the resolved tool surface".into(),
                ));
            }
            let goal = self
                .goal_store
                .confirm(
                    id,
                    revision,
                    goal_environment_from_parts(
                        &self.handle.session_info().cwd,
                        &self.handle.ext().tool_surface_fingerprint(),
                    ),
                )
                .map_err(command_error)?;
            match self.reserve_goal_run(Some(&goal), has_lease) {
                Ok(reserved) => Ok((goal, reserved)),
                Err(error) => {
                    self.fault_after_failed_activation(&goal, &error);
                    Err(error)
                }
            }
        })?;
        self.announce_goal(&goal);
        self.spawn_reserved_goal_run(reserved, lease);
        Ok(goal)
    }

    async fn generate_goal_draft_at_with_timeout_inner(
        &self,
        id: &str,
        revision: u64,
        feedback: &str,
        timeout: Option<std::time::Duration>,
    ) -> RuntimeResult<GoalDraftSnapshot> {
        if !self.handle.ext().has_tool("GoalDraft") {
            return Err(RuntimeError::Configuration(
                "draft generation requires GoalDraft in the resolved tool surface".into(),
            ));
        }
        let goal = self.handle.ext().with_admission_lock(|| {
            let _gate = self.goal_driver.lock_transition();
            self.ensure_goal_activation_allowed()?;
            if let Some(active_turn_id) = self.handle.ext().active_turn_id() {
                return Err(RuntimeError::Busy { active_turn_id });
            }
            let current = self
                .goal_draft_snapshot()
                .ok_or_else(|| RuntimeError::Command("no goal draft".into()))?;
            if current.id != id || current.revision != revision {
                return Err(RuntimeError::Command(
                    "stale draft; reread before refining".into(),
                ));
            }
            self.goal_store
                .transition(
                    &current.id,
                    current.revision,
                    GoalTransition::SetDraftReady { ready: false },
                )
                .map_err(command_error)
        })?;
        self.announce_goal(&goal);
        let prompt = format!(
            "<goal-draft>\nOriginal request: {}\nFeedback: {}\nRead GoalRead. Explore only as needed, preserve every original requirement, and propose a one-level hierarchy of subgoals and observable acceptance criteria with required evidence. Save the full proposal with GoalDraft using the current ID and revision. Ask for clarification if needed; do not execute the proposed work. End by showing the contract and asking the human to confirm its exact version. Only the host can confirm.\n</goal-draft>",
            goal.spec.original_request, feedback
        );
        let source = GoalDraftDiscussion {
            goal_id: goal.id.clone(),
            revision: goal.revision,
            feedback: feedback.into(),
        };
        let store = self.goal_store.clone();
        let expected_id = source.goal_id.clone();
        let expected_rev = source.revision;
        let prompt_for_prepare = prompt.clone();
        let source_for_prepare = source.clone();
        let mut req = InternalTurnRequest::new("goal_draft", prompt);
        req.policy.count_as_user_turn = true;
        req.policy.consume_inbox = false;
        req.hooks.prepare_on_admit = Some(Arc::new(move |_turn_id| {
            let current = store
                .snapshot()
                .filter(|g| g.status == GoalStatus::Draft)
                .ok_or_else(|| RuntimeError::Command("goal is not a draft".into()))?;
            if current.id != expected_id || current.revision != expected_rev {
                return Err(RuntimeError::Command(
                    "draft changed before discussion".into(),
                ));
            }
            let mut message = current.message(GoalMessageKind::Draft, 0);
            message.objective = current.spec.original_request.clone();
            message.feedback = Some(source_for_prepare.feedback.clone());
            Ok(PreparedInternalTurn {
                content: prompt_for_prepare.clone(),
                metadata: serde_json::json!({
                    "goal_draft": source_for_prepare,
                    "goal_message": message,
                }),
                on_rollback: None,
            })
        }));
        let mut stream = self.handle.ext().stream_internal_turn(req)?;
        let turn_id = stream.turn_id().clone();
        let discussion = async {
            while let Some(event) = stream.recv().await {
                if let Some(sink) = &self.goal_driver.sink
                    && let Err(error) = sink.on_event(event).await
                {
                    stream.cancel();
                    stream.outcome().await?;
                    return Err(RuntimeError::Command(error.to_string()));
                }
            }
            stream.outcome().await
        };
        tokio::pin!(discussion);
        let outcome = if let Some(timeout) = timeout {
            match tokio::time::timeout(timeout, &mut discussion).await {
                Ok(result) => result?,
                Err(_) => {
                    self.handle.ext().interrupt_turn_if_owner(&turn_id);
                    discussion.await?;
                    return Err(RuntimeError::Command("draft generation timed out".into()));
                }
            }
        } else {
            discussion.await?
        };
        if outcome.status != TurnStatus::Ok {
            return Err(RuntimeError::Command(format!(
                "draft generation stopped: {:?}",
                outcome.status
            )));
        }
        let draft = self
            .goal_draft_snapshot()
            .ok_or_else(|| RuntimeError::Command("draft changed while generating".into()))?;
        self.announce_goal(&draft);
        Ok(draft)
    }
    fn resume_goal_inner(
        &self,
        id: &str,
        revision: u64,
        lease: Option<Box<dyn GoalRunLease>>,
    ) -> RuntimeResult<GoalSnapshot> {
        let has_lease = lease.is_some();
        let environment = goal_environment_from_parts(
            &self.handle.session_info().cwd,
            &self.handle.ext().tool_surface_fingerprint(),
        );
        let (goal, reserved) = self.handle.ext().with_admission_lock(|| {
            let _gate = self.goal_driver.lock_transition();
            self.ensure_goal_activation_allowed()?;
            self.ensure_goal_submission_available()?;
            if has_lease {
                self.ensure_host_activation_ready()?;
            } else {
                // Resume always intends to start a run.
                self.ensure_goal_executor_available()?;
            }
            let goal = match self.goal_store.transition_from_snapshot_classified(
                id,
                revision,
                |goal| {
                    ensure!(
                        goal.status.can_resume(),
                        "goal cannot resume from status {:?}; drafts require confirmation and completed/cancelled goals cannot resume. Original reason: {}",
                        goal.status,
                        goal.reason.as_deref().unwrap_or("not recorded")
                    );
                    ensure!(
                        self.handle.ext().active_turn_id().is_none(),
                        "previous goal execution has not exited"
                    );
                    Ok(GoalTransition::Resume { environment })
                },
            ) {
                Ok(goal) => goal,
                Err(GoalChangeError::Rejected(error) | GoalChangeError::Publish(error)) => {
                    return Err(command_error(error));
                }
            };
            match self.reserve_goal_run(Some(&goal), has_lease) {
                Ok(reserved) => Ok((goal, reserved)),
                Err(error) => {
                    self.fault_after_failed_activation(&goal, &error);
                    Err(error)
                }
            }
        })?;
        self.announce_goal(&goal);
        self.spawn_reserved_goal_run(reserved, lease);
        Ok(goal)
    }

    fn ensure_goal_submission_available(&self) -> RuntimeResult<()> {
        if !self.handle.ext().has_tool("GoalReview") {
            return Err(RuntimeError::Configuration(
                "goal requires GoalReview in the host's resolved tool surface".into(),
            ));
        }
        Ok(())
    }
    fn prepare_approve_transition(
        &self,
        goal: &GoalSnapshot,
        evidence: Vec<String>,
    ) -> Result<GoalTransition> {
        ensure!(
            goal.spec.acceptance == GoalAcceptance::Human
                && goal.status == GoalStatus::Blocked
                && goal.phase == GoalPhase::Verifying
                && goal
                    .reviews
                    .last()
                    .is_some_and(|r| r.verdict == GoalReviewVerdict::Satisfied),
            "no pending human acceptance"
        );
        let evidence_versions = self.validate_review_evidence(goal)?;
        let checker_evidence_valid = if goal.spec.checker_id.is_some() {
            self.checker_snapshot_matches(goal)?
        } else {
            false
        };
        Ok(GoalTransition::Approve {
            evidence,
            evidence_versions,
            checker_evidence_valid,
            now_unix_secs: goal_now(),
        })
    }

    fn approve_goal_inner(
        &self,
        id: &str,
        revision: u64,
        evidence: Vec<String>,
    ) -> RuntimeResult<GoalSnapshot> {
        // Evidence must be present and non-blank: `vec![]`, `vec![""]` and
        // `vec!["   "]` must all fail, or the recorded basis would be empty.
        if evidence.is_empty() || evidence.iter().any(|item| item.trim().is_empty()) {
            return Err(RuntimeError::Command(
                "human approval requires evidence".into(),
            ));
        }
        let snapshot = self
            .goal_snapshot()
            .filter(|g| g.id == id && g.revision == revision)
            .ok_or_else(|| RuntimeError::Command("no pending human acceptance".into()))?;
        let transition = self
            .prepare_approve_transition(&snapshot, evidence)
            .map_err(|e| RuntimeError::Command(format!("{e:#}")))?;
        self.goal_control_with(
            id,
            revision,
            move |g| {
                ensure!(g.revision == snapshot.revision, "stale goal revision");
                Ok(transition)
            },
            false,
            false,
        )
    }

    async fn approve_goal_async_inner(
        &self,
        id: &str,
        revision: u64,
        evidence: Vec<String>,
    ) -> RuntimeResult<GoalSnapshot> {
        if evidence.is_empty() || evidence.iter().any(|item| item.trim().is_empty()) {
            return Err(RuntimeError::Command(
                "human approval requires evidence".into(),
            ));
        }
        let snapshot = self
            .goal_snapshot()
            .filter(|g| g.id == id && g.revision == revision)
            .ok_or_else(|| RuntimeError::Command("no pending human acceptance".into()))?;
        let handle = self.clone();
        let snap_for_hash = snapshot.clone();
        let transition = tokio::task::spawn_blocking(move || {
            handle.prepare_approve_transition(&snap_for_hash, evidence)
        })
        .await
        .map_err(|e| RuntimeError::Command(format!("goal approval verification task failed: {e}")))?
        .map_err(|e| RuntimeError::Command(format!("{e:#}")))?;
        self.goal_control_with(
            id,
            revision,
            move |g| {
                ensure!(g.revision == snapshot.revision, "stale goal revision");
                Ok(transition)
            },
            false,
            false,
        )
    }
    fn goal_control(
        &self,
        id: &str,
        revision: u64,
        transition: GoalTransition,
        interrupt: bool,
    ) -> RuntimeResult<GoalSnapshot> {
        let check_idle_turn = matches!(transition, GoalTransition::Resume { .. });
        self.goal_control_with(
            id,
            revision,
            move |_| Ok(transition),
            interrupt,
            check_idle_turn,
        )
    }

    fn goal_control_with(
        &self,
        id: &str,
        revision: u64,
        prepare: impl FnOnce(&GoalSnapshot) -> Result<GoalTransition>,
        interrupt: bool,
        check_idle_turn: bool,
    ) -> RuntimeResult<GoalSnapshot> {
        let run = || {
            let _gate = self.goal_driver.lock_transition();
            if let Err(error) = self.ensure_goal_control_open() {
                // A latched session cannot persist a stop intent either: latch the
                // stop so the run does not keep executing on a command that was
                // refused.
                if interrupt {
                    self.stop_run_after_failed_stop_intent(&format!("{error}"));
                }
                return Err(error);
            }
            let g = match self
                .goal_store
                .transition_from_snapshot_classified(id, revision, |goal| {
                    if check_idle_turn {
                        ensure!(
                            goal.status.can_resume(),
                            "goal cannot resume from status {:?}; drafts require confirmation and completed/cancelled goals cannot resume. Original reason: {}",
                            goal.status,
                            goal.reason.as_deref().unwrap_or("not recorded")
                        );
                        ensure!(
                            self.handle.ext().active_turn_id().is_none(),
                            "previous goal execution has not exited"
                        );
                    }
                    prepare(goal)
                }) {
                Ok(goal) => goal,
                Err(GoalChangeError::Rejected(error)) => {
                    // A stale revision or an invalid transition rejects the
                    // command, not the run: it must not stop a live execution.
                    return Err(command_error(error));
                }
                Err(GoalChangeError::Publish(error)) => {
                    // The intent could not be stored. A stop command must not read
                    // as a saved pause: latch the stop for the current run so it
                    // cannot keep scheduling or commit success, and report the
                    // refusal instead of a success.
                    if interrupt {
                        self.stop_run_after_failed_stop_intent(&format!("{error:#}"));
                    }
                    return Err(command_error(error));
                }
            };
            if interrupt {
                self.handle.ext().interrupt_turn_gate();
            }
            Ok(g)
        };
        let g = if check_idle_turn {
            self.handle.ext().with_admission_lock(run)?
        } else {
            run()?
        };
        self.announce_goal(&g);
        Ok(g)
    }

    pub(crate) fn stop_run_after_failed_stop_intent(&self, error: &str) {
        latch_stopping_after_failed_stop_intent(&self.goal_driver, error);
        self.handle.ext().interrupt_turn_gate();
    }

    /// A run can only be started from a scheduler, and the contract must never
    /// be published `active` when that is known to be impossible: verify it
    /// before any state write, never after one.
    fn ensure_goal_executor_available(&self) -> RuntimeResult<()> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(RuntimeError::Command(
                "goal scheduling requires a running async runtime".into(),
            ));
        }
        Ok(())
    }

    /// Latch a stable fault when an activation wrote its contract but could
    /// not start the run.
    ///
    /// The write cannot be undone; leaving the driver `Idle` would present an
    /// `active` goal that nothing drives. The fault is terminal for this
    /// runtime (reopen to recover) and the caller still receives the error.
    fn fault_after_failed_activation(&self, goal: &GoalSnapshot, error: &RuntimeError) {
        if self.handle.ext().is_closed() || self.handle.ext().is_closing() {
            return;
        }
        if !self
            .goal_snapshot()
            .is_some_and(|g| g.id == goal.id && g.status == GoalStatus::Active)
        {
            return;
        }
        let mut control = self.goal_driver.lock_control();
        if !matches!(control.driver, DriverState::Idle) {
            return;
        }
        let run_id = control.next_run_id;
        control.next_run_id = run_id.saturating_add(1);
        self.goal_driver.set_driver_locked(
            &mut control,
            DriverState::Faulted {
                run_id,
                goal_id: goal.id.clone(),
                error: format!("goal activation could not start a run: {error}"),
            },
        );
    }
    pub(crate) fn announce_goal(&self, goal: &GoalSnapshot) {
        let payload = serde_json::json!({ "goal": goal });
        self.handle
            .ext()
            .emit_extension_event(crate::events::GOAL_UPDATED_EVENT, payload.clone());
        if goal.status.is_terminal() {
            self.handle
                .ext()
                .emit_live_extension_event(crate::events::GOAL_FINISHED_EVENT, payload);
        }
        if let Some(stage) = goal.review_stage {
            let label = match stage {
                GoalReviewStage::Screening => "screening completion",
                GoalReviewStage::Inspecting => "inspecting evidence",
                GoalReviewStage::Adjudicating => "adjudicating review",
            };
            self.handle
                .ext()
                .render_info(&format!("Goal {}: {label}", goal.id));
        }
        self.handle.ext().render_info(&format!(
            "Goal {:?}: {} ({} turns remaining; acceptance {:?}; basis {:?})",
            goal.status,
            goal.reason.as_deref().unwrap_or(&goal.spec.objective),
            goal.remaining_turns(),
            goal.spec.acceptance,
            goal.completion_basis
        ));
    }

    fn start_goal_driver_inner(&self) -> RuntimeResult<()> {
        self.ensure_goal_activation_allowed()?;
        self.goal_driver.lock_control().enabled = true;
        Ok(())
    }

    /// Refuse activation when the driver already stopped for good.
    ///
    /// A latched persistence fault or a closed session is refused too: an
    /// active goal must never be left behind without a driver that can run it.
    fn ensure_goal_activation_allowed(&self) -> RuntimeResult<()> {
        self.ensure_goal_control_open()?;
        let control = self.goal_driver.lock_control();
        match &control.driver {
            DriverState::Closed => Err(RuntimeError::Closed),
            DriverState::Faulted { error, .. } => Err(RuntimeError::Command(format!(
                "goal driver stopped after an unrecoverable failure: {error}"
            ))),
            _ => Ok(()),
        }
    }

    /// Start a run without a host lease (best-effort lifecycle callers).
    pub(crate) fn schedule_goal(&self) -> RuntimeResult<()> {
        self.start_goal_run(None)
    }

    /// A host-managed activation must own the run it starts.
    ///
    /// An existing run would strand the lease while the old run keeps
    /// scheduling, a disabled driver would leave an active goal that nothing
    /// runs, and a missing scheduler would leave it active with no worker:
    /// all are refused before the lease is accepted and before any state is
    /// written.
    fn ensure_host_activation_ready(&self) -> RuntimeResult<()> {
        self.ensure_goal_driver_idle()?;
        if !self.goal_driver.lock_control().enabled {
            return Err(RuntimeError::Configuration(
                "goal driver is not enabled; start it before a host-managed activation".into(),
            ));
        }
        self.ensure_goal_executor_available()?;
        Ok(())
    }

    /// Refuse a host-managed activation while a run still owns the driver.
    fn ensure_goal_driver_idle(&self) -> RuntimeResult<()> {
        match self.goal_driver.state() {
            DriverState::Idle => Ok(()),
            DriverState::Closed => Err(RuntimeError::Closed),
            DriverState::Faulted { error, .. } => Err(RuntimeError::Command(format!(
                "goal driver stopped after an unrecoverable failure: {error}"
            ))),
            DriverState::Running { .. } | DriverState::Stopping { .. } => Err(RuntimeError::Busy {
                active_turn_id: TurnId::new("goal run in progress"),
            }),
        }
    }

    /// Start one run if the driver is idle, enabled, and has active work.
    ///
    /// Unrecoverable failures are terminal for this runtime: the failed status
    /// may not be publishable (a latched journal), so a restart loop would spin
    /// on a disk state that still reads `active`. `Faulted` therefore refuses
    /// new runs until the session is reopened. A host lease travels with the
    /// admitted run: it lives in the RunGuard and is destroyed when the run
    /// ends or when this call refuses to start one.
    fn reserve_goal_run(
        &self,
        activated_goal: Option<&GoalSnapshot>,
        has_lease: bool,
    ) -> RuntimeResult<Option<(tokio::runtime::Handle, u64, String)>> {
        let mut control = self.goal_driver.lock_control();
        match &control.driver {
            DriverState::Closed => return Err(RuntimeError::Closed),
            DriverState::Running { .. } | DriverState::Stopping { .. } => {
                if has_lease {
                    // A host lease is only valid when this call starts the
                    // run; silently dropping it would under-count capacity.
                    return Err(RuntimeError::Command(
                        "a goal run is already scheduled".into(),
                    ));
                }
                return Ok(None);
            }
            DriverState::Faulted { error, .. } => {
                return Err(RuntimeError::Command(format!(
                    "goal driver stopped after an unrecoverable failure: {error}"
                )));
            }
            DriverState::Idle => {}
        }
        if !control.enabled || self.handle.ext().is_closed() {
            if has_lease {
                return Err(if self.handle.ext().is_closed() {
                    RuntimeError::Closed
                } else {
                    RuntimeError::Command("goal driver is not enabled".into())
                });
            }
            return Ok(None);
        }
        self.ensure_goal_control_open()?;
        let active_goal = activated_goal
            .filter(|g| g.status == GoalStatus::Active)
            .cloned()
            .or_else(|| {
                self.goal_snapshot()
                    .filter(|g| g.status == GoalStatus::Active)
            });
        let Some(goal) = active_goal else {
            if has_lease {
                return Err(RuntimeError::Command(
                    "no active goal is available to run".into(),
                ));
            }
            return Ok(None);
        };
        // Verify the execution environment only when we actually need to
        // spawn a run, and before mutating `control.driver` to Running.
        let runtime_handle = tokio::runtime::Handle::try_current().map_err(|_| {
            RuntimeError::Command("goal scheduling requires a running async runtime".into())
        })?;
        let run_id = control.next_run_id;
        control.next_run_id = run_id.saturating_add(1);
        let goal_id = goal.id.clone();
        self.goal_driver.set_driver_locked(
            &mut control,
            DriverState::Running {
                run_id,
                goal_id: goal_id.clone(),
            },
        );
        Ok(Some((runtime_handle, run_id, goal_id)))
    }

    fn spawn_reserved_goal_run(
        &self,
        reserved: Option<(tokio::runtime::Handle, u64, String)>,
        lease: Option<Box<dyn GoalRunLease>>,
    ) {
        let Some((runtime_handle, run_id, goal_id)) = reserved else {
            return;
        };
        let handle = self.clone();
        runtime_handle.spawn(async move {
            handle.run_goal_worker(run_id, goal_id, lease).await;
        });
    }

    fn start_goal_run(&self, lease: Option<Box<dyn GoalRunLease>>) -> RuntimeResult<()> {
        let reserved = self.reserve_goal_run(None, lease.is_some())?;
        self.spawn_reserved_goal_run(reserved, lease);
        Ok(())
    }
}

pub(crate) fn latch_stopping_after_failed_stop_intent(goal_driver: &GoalDriver, error: &str) {
    let fault = format!("goal stop intent could not be persisted: {error}");
    let mut control = goal_driver.lock_control();
    match &control.driver {
        DriverState::Running { run_id, goal_id } => {
            let (run_id, goal_id) = (*run_id, goal_id.clone());
            goal_driver.set_driver_locked(
                &mut control,
                DriverState::Stopping {
                    run_id,
                    goal_id,
                    reason: fault,
                },
            );
        }
        DriverState::Stopping { .. } => {}
        _ => {}
    }
}
