use super::*;

// Shared by ordinary V2 checkpoints and candidate completion. Replay is exact
// checkpoint evidence, independent of later task-level trigger publication.
pub(super) fn decode_checkpoint_evidence_v2(
    terminal_json: Option<&str>,
    policy_trigger_json: Option<&str>,
) -> Result<(), BridgeError> {
    if let Some(terminal) = terminal_json {
        bridge_core::execution_policy::NodeTerminalV1::decode_canonical(terminal.as_bytes())
            .map_err(|_| BridgeError::StoreFailure)?;
    } else if policy_trigger_json.is_some() {
        return Err(BridgeError::StoreFailure);
    }
    if let Some(trigger) = policy_trigger_json {
        bridge_core::execution_policy::PolicyTriggerV1::decode_canonical(trigger.as_bytes())
            .map_err(|_| BridgeError::StoreFailure)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_checkpoint_v2(
    conn: &rusqlite::Connection,
    task: &TaskId,
    node: &NodeId,
    output: &str,
    ok: bool,
    usage_json: Option<&str>,
    terminal_json: Option<&str>,
    policy_trigger_json: Option<&str>,
) -> Result<Option<i64>, BridgeError> {
    decode_checkpoint_evidence_v2(terminal_json, policy_trigger_json)?;
    type CheckpointRow = (
        String,
        i64,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let existing: Option<CheckpointRow> = conn
        .query_row(
            "SELECT output, ok, seq, usage_json, terminal_json, policy_trigger_json
                 FROM task_node_checkpoints WHERE task_id=?1 AND node_id=?2",
            rusqlite::params![task.as_str(), node.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(|_| BridgeError::StoreFailure)?;
    let stored_trigger: Option<String> = conn
        .query_row(
            "SELECT policy_trigger_json FROM tasks WHERE id=?1",
            rusqlite::params![task.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| BridgeError::StoreFailure)?
        .ok_or(BridgeError::StoreFailure)?;
    if let Some((
        stored_output,
        stored_ok,
        stored_seq,
        stored_usage,
        stored_terminal,
        stored_checkpoint_trigger,
    )) = existing
    {
        if stored_output == output
            && stored_ok == i64::from(ok)
            && stored_usage.as_deref() == usage_json
            && stored_terminal.as_deref() == terminal_json
            && stored_checkpoint_trigger.as_deref() == policy_trigger_json
        {
            return Ok(Some(stored_seq));
        }
        return Err(BridgeError::StoreFailure);
    }
    if let Some(trigger) = policy_trigger_json {
        if stored_trigger
            .as_deref()
            .is_some_and(|stored| stored != trigger)
        {
            return Err(BridgeError::StoreFailure);
        }
        conn.execute(
            "UPDATE tasks SET policy_trigger_json=?2 WHERE id=?1",
            rusqlite::params![task.as_str(), trigger],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
    }
    Ok(None)
}

// Recovery and preparation share the usage -> primary lock/transaction order.
// Both databases remain pinned while validating evidence and granting a visit.
pub(super) fn candidate_owner_v1(
    conn: &rusqlite::Connection,
    task: &TaskId,
    owner: &bridge_core::ids::AttemptIdentity,
) -> Result<(), BridgeError> {
    let admitted = |ordinal| {
        conn.query_row(
        "SELECT attempt_id FROM attempt_identities WHERE execution_id=?1 AND task_id=?2 AND ordinal=?3",
        rusqlite::params![owner.execution_id.as_str(), task.as_str(), ordinal], |r| r.get::<_, String>(0),
    ).map_err(|_| BridgeError::StoreFailure)
    };
    if owner.execution_id.as_str() != task.as_str()
        || admitted(owner.ordinal)? != owner.attempt_id.as_str()
        || if owner.ordinal == 0 {
            owner.parent_attempt_id.is_some()
        } else {
            owner.parent_attempt_id.as_ref().map(|id| id.as_str())
                != Some(admitted(owner.ordinal - 1)?.as_str())
        }
    {
        return Err(BridgeError::InvalidStateTransition);
    }
    Ok(())
}

pub(super) fn candidate_evidence_v1(
    conn: &rusqlite::Connection,
    usage: &rusqlite::Connection,
    task: &TaskId,
    node: &NodeId,
    progress: &bridge_core::task_store::CandidateProgressV1,
) -> Result<bridge_core::ids::AttemptIdentity, BridgeError> {
    let json: String = conn
        .query_row(
            "SELECT locator_json FROM task_attempt_locators WHERE task_id=?1",
            [task.as_str()],
            |r| r.get(0),
        )
        .map_err(|_| BridgeError::StoreFailure)?;
    let current: bridge_core::task_store::TaskAttemptLocator =
        serde_json::from_str(&json).map_err(|_| BridgeError::StoreFailure)?;
    candidate_owner_v1(conn, task, &current.identity)?;
    let workflow: String = conn
        .query_row(
            "SELECT workflow FROM tasks WHERE id=?1",
            [task.as_str()],
            |r| r.get(0),
        )
        .map_err(|_| BridgeError::StoreFailure)?;
    let mut rows = Vec::new();
    for visit in &progress.visits {
        candidate_owner_v1(conn, task, &visit.owner)?;
        if visit.owner.ordinal > current.identity.ordinal {
            return Err(BridgeError::InvalidStateTransition);
        }
        let json: String = usage
            .query_row(
                "SELECT record_json FROM usage_attempts_v1 WHERE id=?1",
                [&visit.accounting_id],
                |r| r.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let row: UsageAttemptV1 =
            serde_json::from_str(&json).map_err(|_| BridgeError::StoreFailure)?;
        if row.id != visit.accounting_id {
            return Err(BridgeError::InvalidStateTransition);
        }
        rows.push(row);
    }
    progress.validate_accounting(&rows, &workflow, node)?;
    let checkpoint = conn.query_row(
        "SELECT output,ok,usage_json,terminal_json,policy_trigger_json FROM task_node_checkpoints WHERE task_id=?1 AND node_id=?2",
        rusqlite::params![task.as_str(), node.as_str()], |r| Ok((
            r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?, r.get::<_, Option<String>>(4)?,
        )),
    ).optional().map_err(|_| BridgeError::StoreFailure)?;
    match (&progress.terminal, checkpoint) {
        (None, None) => {}
        (Some(output), Some((text, ok, usage, terminal, trigger))) => {
            decode_checkpoint_evidence_v2(terminal.as_deref(), trigger.as_deref())?;
            let usage = usage
                .map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|_| BridgeError::StoreFailure)?;
            if text != output.output || ok != i64::from(output.ok) || usage != output.usage {
                return Err(BridgeError::InvalidStateTransition);
            }
        }
        _ => return Err(BridgeError::InvalidStateTransition),
    }
    Ok(current.identity)
}

impl SqliteStore {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn claim_resume_attempt_with_locator_inner(
        &self,
        task: &TaskId,
        cap: u32,
        now_ms: i64,
        expected: &bridge_core::task_store::TaskAttemptLocator,
        next: &bridge_core::task_store::TaskAttemptLocator,
        generation: Option<u32>,
    ) -> Result<bridge_core::task_store::ResumeClaim, BridgeError> {
        use bridge_core::task_store::ResumeClaim;
        if !expected.belongs_to(task) || !next.is_direct_successor_of(expected) {
            return Err(BridgeError::StoreFailure);
        }
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        let current: Option<(i64, String, String)> = tx
            .query_row(
                "SELECT t.resume_attempts, t.status, l.locator_json
                 FROM tasks t
                 JOIN task_attempt_locators l ON l.task_id=t.id
                 WHERE t.id=?1",
                rusqlite::params![task.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let (attempts, status, locator_json) = current.ok_or(BridgeError::StoreFailure)?;
        let current_locator: bridge_core::task_store::TaskAttemptLocator =
            serde_json::from_str(&locator_json).map_err(|_| BridgeError::StoreFailure)?;
        if generation.is_some() && self.recovery.claimed(task) {
            return Err(BridgeError::StoreFailure);
        }
        if status != "working"
            || generation.is_some_and(|n| i64::from(n) != attempts)
            || &current_locator != expected
        {
            return Err(BridgeError::StoreFailure);
        }
        if attempts >= i64::from(cap) {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(ResumeClaim::Exhausted);
        }
        let next_attempt = attempts.checked_add(1).ok_or(BridgeError::StoreFailure)?;
        let next_json = serde_json::to_string(next).map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface, history_disposition)
             VALUES(?1, ?2, ?3, ?4, 'served_task', 0)",
            rusqlite::params![
                next.identity.attempt_id.as_str(),
                next.identity.execution_id.as_str(),
                i64::from(next.identity.ordinal),
                task.as_str()
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let task_changed = tx
            .execute(
                "UPDATE tasks
                 SET resume_attempts=?2, last_resume_ms=?3, updated_ms=?4
                 WHERE id=?1 AND status='working' AND resume_attempts=?5",
                rusqlite::params![
                    task.as_str(),
                    next_attempt,
                    now_ms,
                    durable_retention_ms(now_ms),
                    attempts
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let locator_changed = tx
            .execute(
                "UPDATE task_attempt_locators SET locator_json=?2
                 WHERE task_id=?1 AND locator_json=?3",
                rusqlite::params![task.as_str(), next_json, locator_json],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if task_changed != 1 || locator_changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        if generation.is_some() {
            self.recovery.mark_claimed(task, &next.identity.attempt_id);
        }
        Ok(ResumeClaim::Resumable {
            attempt: u32::try_from(next_attempt).map_err(|_| BridgeError::StoreFailure)?,
        })
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn set_terminal_sequenced_inner(
        &self,
        task: &TaskId,
        operation_id: &OperationId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
        generation: Option<u32>,
    ) -> Result<i64, BridgeError> {
        let workflow_outcome = match status {
            bridge_core::task_store::TaskRecordStatus::Completed => "completed",
            bridge_core::task_store::TaskRecordStatus::Failed => "failed",
            bridge_core::task_store::TaskRecordStatus::Canceled => "canceled",
            bridge_core::task_store::TaskRecordStatus::Interrupted => "interrupted",
            bridge_core::task_store::TaskRecordStatus::Working => {
                return Err(BridgeError::StoreFailure);
            }
        };
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        if generation.is_some() && self.recovery.claimed(task) {
            return Err(BridgeError::StoreFailure);
        }
        // Reject a late recovery refusal in the same transaction that allocates
        // its sequence: a preceding coordinator read cannot fence completion.
        let n = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq = last_event_seq + 1,
                    last_artifact_ms = CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END
                 WHERE id=?1 AND terminal_projection_ready=1
                   AND (?3 <> 'interrupted' OR status='working') AND (?4 IS NULL OR (status='working' AND resume_attempts=?4))",
                rusqlite::params![
                    task.as_str(),
                    durable_retention_ms((self.now_ms)()),
                    status.as_str(), generation
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if n == 0 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        // Write the terminal status, result, error, and record terminal_seq.
        tx.execute(
            "UPDATE tasks SET status=?2, result=?3, error=?4, updated_ms=?5, terminal_seq=?6,
                workflow_outcome=?7,
                terminal_projection_ready=1, terminal_projection_attempt_id=NULL,
                terminal_projection_json=NULL WHERE id=?1",
            rusqlite::params![
                task.as_str(),
                status.as_str(),
                result,
                error,
                durable_retention_ms(ts),
                seq,
                workflow_outcome,
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        // Clear all start rows for this task.
        tx.execute(
            "DELETE FROM task_node_starts WHERE task_id=?1",
            rusqlite::params![task.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: bridge_core::orch::OrchEventKind::Terminal {
                status: bridge_core::task_store::terminal_status_from_record(&status),
                output: result.or(error).unwrap_or("").to_string(),
            },
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }
}

#[async_trait::async_trait]
impl bridge_core::task_store::TaskStore for SqliteStore {
    fn recovery_fence(&self) -> Option<&bridge_core::task_store::RecoveryFence> {
        Some(&self.recovery)
    }

    async fn admit_usage_attempt_v1(
        &self,
        policy: Option<&bridge_core::governance::BudgetPolicyV1>,
        attempt: &bridge_core::ids::AttemptId,
        context: &bridge_core::governance::BudgetContextV1,
        candidate: &bridge_core::governance::BudgetCandidateV1,
    ) -> bridge_core::governance::BudgetAdmissionOutcomeV1 {
        use bridge_core::governance::*;
        match self.with_usage_conn(|conn| {
            crate::governance::admit(conn, policy, attempt, context, candidate, &*self.now_ms, &|row, coverage| {
                let primary = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
                // The initial ledger row proves birth during coverage. A still-active initial
                // attempt with no dispatch also proves a fresh lazy-initialization bootstrap;
                // do not backdate global/day coverage or infer birth from missing usage rows.
                primary.query_row("SELECT EXISTS(SELECT 1 FROM workflow_attempt_summaries
                    WHERE execution_id=?1 AND ordinal=0 AND parent_attempt_id IS NULL
                    AND (started_ms>=?2 OR (attempt_id=?3 AND status='active'
                        AND prompt_acceptance='not_dispatched' AND
                        (SELECT count(*) FROM workflow_attempt_summaries WHERE execution_id=?1)=1)))",
                    rusqlite::params![row.attribution.execution, coverage, row.attribution.run_attempt], |r| r.get(0))
                    .map_err(|_| BridgeError::StoreFailure)
            })
        }) {
            Ok(outcome) => outcome,
            Err(BridgeError::BudgetRefused { refusal }) => {
                BudgetAdmissionOutcomeV1::Refused(*refusal)
            }
            Err(_) => BudgetAdmissionOutcomeV1::Refused(BudgetRefusalV1::new(
                BudgetRefusalReasonV1::AccountingUnavailable,
            )),
        }
    }
    async fn start_usage_attempt_v1(&self, row: &UsageAttemptV1) -> Result<(), BridgeError> {
        bridge_core::ids::AttemptId::parse(&row.id)?;
        if row.dispatched
            || row.finalized
            || row.cost_invalid
            || row.usage != Default::default()
            || row.utc_day != row.started_ms.div_euclid(86_400_000)
            || row
                .attribution
                .execution
                .as_deref()
                .and_then(|s| bridge_core::ids::ExecutionId::parse(s).ok())
                .is_none()
            || row
                .attribution
                .run_attempt
                .as_deref()
                .and_then(|s| bridge_core::ids::AttemptId::parse(s).ok())
                .is_none()
        {
            return Err(BridgeError::StoreFailure);
        }
        self.with_usage_conn(|conn| {
            let json = serde_json::to_string(row).map_err(|_| BridgeError::StoreFailure)?;
            conn.execute(
                "INSERT INTO usage_attempts_v1 VALUES(?1, ?2)",
                rusqlite::params![row.id, json],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
            Ok(())
        })
    }
    async fn update_usage_attempt_v1(
        &self,
        id: &str,
        dispatched: bool,
        usage: Option<bridge_core::orch::UsageSnapshot>,
        finalized: bool,
    ) -> Result<(), BridgeError> {
        self.update_usage_attempt_with_resolved_model_v1(id, dispatched, usage, finalized, None)
            .await
    }
    async fn update_usage_attempt_with_resolved_model_v1(
        &self,
        id: &str,
        dispatched: bool,
        usage: Option<bridge_core::orch::UsageSnapshot>,
        finalized: bool,
        resolved_raw_model: Option<&str>,
    ) -> Result<(), BridgeError> {
        self.with_usage_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| BridgeError::StoreFailure)?;
            let json: String = tx
                .query_row(
                    "SELECT record_json FROM usage_attempts_v1 WHERE id=?1",
                    [id],
                    |r| r.get(0),
                )
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut row: UsageAttemptV1 =
                serde_json::from_str(&json).map_err(|_| BridgeError::StoreFailure)?;
            let mut overrun = false;
            if !row.finalized {
                row.dispatched |= dispatched;
                if let Some(raw) = resolved_raw_model
                    .and_then(bridge_core::accounting::sanitize_resolved_raw_model)
                {
                    if row.attribution.resolved_raw_model.is_none() {
                        row.attribution.resolved_raw_model = Some(raw.to_owned());
                    }
                }
                if let Some(usage) = usage {
                    row.observe(usage);
                }
                row.finalized = finalized;
                overrun = crate::governance::reconcile(&tx, &row)?;
                let json = serde_json::to_string(&row).map_err(|_| BridgeError::StoreFailure)?;
                tx.execute(
                    "UPDATE usage_attempts_v1 SET record_json=?2 WHERE id=?1",
                    rusqlite::params![id, json],
                )
                .map_err(|_| BridgeError::StoreFailure)?;
            }
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            if overrun {
                if tracing::enabled!(target: "bridge_store::sqlite", tracing::Level::WARN) {
                    tracing::warn!(
                        target: "bridge_store::sqlite",
                        "governed turn completed above its token allowance"
                    );
                } else {
                    eprintln!("governed turn completed above its token allowance");
                }
            }
            Ok(())
        })
    }
    async fn ensure_usage_coverage_v1(&self) -> Result<(), BridgeError> {
        self.with_usage_conn(|_| Ok(()))
    }
    async fn usage_summary_v1(&self, query: &UsageQueryV1) -> Result<UsageSummaryV1, BridgeError> {
        self.with_usage_conn(|conn| {
            let coverage = conn
                .query_row(
                    "SELECT started_ms FROM usage_coverage_v1 WHERE singleton=1",
                    [],
                    |r| r.get(0),
                )
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut stmt = conn
                .prepare("SELECT record_json FROM usage_attempts_v1 ORDER BY id")
                .map_err(|_| BridgeError::StoreFailure)?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut attempts = Vec::new();
            for row in rows {
                attempts.push(
                    serde_json::from_str(&row.map_err(|_| BridgeError::StoreFailure)?)
                        .map_err(|_| BridgeError::StoreFailure)?,
                );
            }
            summarize_v1(coverage, attempts, query)
        })
    }

    fn workflow_ledger_admission(&self) -> bridge_core::execution_policy::LedgerAdmissionV1 {
        bridge_core::execution_policy::LedgerAdmissionV1::DurablePrimaryTaskStore
    }

    async fn create(&self, rec: &bridge_core::task_store::TaskRecord) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO tasks(id, workflow, status, result, error, created_ms, updated_ms,
                               last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                               journal_complete_from_birth, batch_id, item_id, artifacts_purged_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, ?14, ?15)",
            rusqlite::params![
                rec.id.as_str(),
                rec.workflow,
                rec.status.as_str(),
                rec.result,
                rec.error,
                rec.created_ms,
                rec.updated_ms,
                rec.last_artifact_ms,
                rec.input,
                rec.workflow_spec_json,
                rec.resume_attempts as i64,
                rec.session_cwd,
                rec.batch_id.as_ref().map(|b| b.as_str()),
                rec.item_id,
                rec.artifacts_purged_at
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn create_with_attempt_locator(
        &self,
        rec: &bridge_core::task_store::TaskRecord,
        locator: &bridge_core::task_store::TaskAttemptLocator,
    ) -> Result<(), BridgeError> {
        if !locator.belongs_to(&rec.id) {
            return Err(BridgeError::StoreFailure);
        }
        let json = serde_json::to_string(locator).map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        tx.execute(
            "INSERT INTO tasks(id, workflow, status, result, error, created_ms, updated_ms,
                               last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                               journal_complete_from_birth, batch_id, item_id, artifacts_purged_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, ?14, ?15)",
            rusqlite::params![
                rec.id.as_str(),
                rec.workflow,
                rec.status.as_str(),
                rec.result,
                rec.error,
                rec.created_ms,
                rec.updated_ms,
                rec.last_artifact_ms,
                rec.input,
                rec.workflow_spec_json,
                i64::from(rec.resume_attempts),
                rec.session_cwd,
                rec.batch_id.as_ref().map(|b| b.as_str()),
                rec.item_id,
                rec.artifacts_purged_at
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface, history_disposition)
             VALUES(?1, ?2, ?3, ?4, 'served_task', 0)",
            rusqlite::params![
                locator.identity.attempt_id.as_str(),
                locator.identity.execution_id.as_str(),
                i64::from(locator.identity.ordinal),
                rec.id.as_str()
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO task_attempt_locators(task_id, locator_json) VALUES(?1, ?2)",
            rusqlite::params![rec.id.as_str(), json],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)
    }

    async fn create_with_attempt_locator_and_v3_reservation(
        &self,
        rec: &bridge_core::task_store::TaskRecord,
        locator: &bridge_core::task_store::TaskAttemptLocator,
        reservation: &bridge_core::workflow_history::AttemptReservationV3,
    ) -> Result<(), BridgeError> {
        reservation
            .validate()
            .map_err(|_| BridgeError::StoreFailure)?;
        if rec.status != bridge_core::task_store::TaskRecordStatus::Working
            || rec.workflow_spec_json.as_deref().is_none_or(str::is_empty)
            || !locator.belongs_to(&rec.id)
            || locator.telemetry_unavailable.is_some()
            || reservation.reservation.task_id.as_ref() != Some(&rec.id)
            || reservation.reservation.workflow != rec.workflow
            || reservation.reservation.identity != locator.identity
            || locator.identity.ordinal != 0
            || locator.identity.parent_attempt_id.is_some()
        {
            return Err(BridgeError::StoreFailure);
        }
        let marker = bridge_core::task_store::validate_atomic_v3_admission_marker(
            rec,
            locator,
            reservation,
        )?;
        let mut flights = HashSet::with_capacity(reservation.nodes.len());
        let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
        let cleanup_rows = reservation
            .nodes
            .iter()
            .map(|node| {
                if !flights.insert(node.resource_flight_id.as_str()) {
                    return Err(BridgeError::StoreFailure);
                }
                let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::pending(
                    node.resource_flight_id.clone(),
                );
                cleanup
                    .validate_for_attempt(&locator.identity.attempt_id, &node.resource_flight_id)
                    .map_err(|_| BridgeError::StoreFailure)?;
                let cleanup_json = String::from_utf8(
                    cleanup
                        .encode_canonical()
                        .map_err(|_| BridgeError::StoreFailure)?,
                )
                .map_err(|_| BridgeError::StoreFailure)?;
                Ok::<_, BridgeError>((node.resource_flight_id.as_str().to_owned(), cleanup_json))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let json = serde_json::to_string(locator).map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        for node in &reservation.nodes {
            let existing_flight: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM task_node_terminals_v3 WHERE resource_flight_id=?1 LIMIT 1",
                    rusqlite::params![node.resource_flight_id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| BridgeError::StoreFailure)?;
            if existing_flight.is_some() {
                return Err(BridgeError::StoreFailure);
            }
        }
        tx.execute(
            "INSERT INTO tasks(id, workflow, status, result, error, created_ms, updated_ms,
                               last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                               journal_complete_from_birth, batch_id, item_id, artifacts_purged_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, ?14, ?15)",
            rusqlite::params![
                rec.id.as_str(),
                rec.workflow,
                rec.status.as_str(),
                rec.result,
                rec.error,
                rec.created_ms,
                rec.updated_ms,
                rec.last_artifact_ms,
                rec.input,
                rec.workflow_spec_json,
                i64::from(rec.resume_attempts),
                rec.session_cwd,
                rec.batch_id.as_ref().map(|b| b.as_str()),
                rec.item_id,
                rec.artifacts_purged_at
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface, history_disposition)
             VALUES(?1, ?2, ?3, ?4, 'served_task', 0)",
            rusqlite::params![
                locator.identity.attempt_id.as_str(),
                locator.identity.execution_id.as_str(),
                i64::from(locator.identity.ordinal),
                rec.id.as_str()
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO task_attempt_locators(task_id, locator_json) VALUES(?1, ?2)",
            rusqlite::params![rec.id.as_str(), json],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let mut insert = tx
            .prepare(
                "INSERT INTO task_node_terminals_v3(
                    task_id, attempt_id, node_id, resource_flight_id,
                    primary_json, cleanup_json, primary_seq, cleanup_seq
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL)",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        for (node, (flight, cleanup_json)) in reservation.nodes.iter().zip(&cleanup_rows) {
            let changed = insert
                .execute(rusqlite::params![
                    rec.id.as_str(),
                    locator.identity.attempt_id.as_str(),
                    node.node.as_str(),
                    flight,
                    placeholder.as_str(),
                    cleanup_json
                ])
                .map_err(|_| BridgeError::StoreFailure)?;
            if changed != 1 {
                return Err(BridgeError::StoreFailure);
            }
        }
        drop(insert);
        tx.execute(
            "INSERT INTO task_v3_atomic_admissions(
                 task_id, attempt_id, workflow_snapshot_json, roster_json)
             VALUES(?1, ?2, ?3, ?4)",
            rusqlite::params![
                rec.id.as_str(),
                locator.identity.attempt_id.as_str(),
                marker.workflow_snapshot_json,
                marker.roster_json,
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)
    }

    async fn set_terminal(
        &self,
        id: &TaskId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        updated_ms: i64,
    ) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE tasks SET status=?2, result=?3, error=?4, updated_ms=?5,
                    terminal_projection_ready=1, terminal_projection_attempt_id=NULL,
                    terminal_projection_json=NULL WHERE id=?1 AND terminal_projection_ready=1",
                rusqlite::params![
                    id.as_str(),
                    status.as_str(),
                    result,
                    error,
                    durable_retention_ms(updated_ms)
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if n == 0 {
            return Err(BridgeError::StoreFailure);
        }
        Ok(())
    }

    async fn put_attempt_locator(
        &self,
        task: &TaskId,
        locator: &bridge_core::task_store::TaskAttemptLocator,
    ) -> Result<(), BridgeError> {
        if !locator.belongs_to(task) {
            return Err(BridgeError::StoreFailure);
        }
        let json = serde_json::to_string(locator).map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        tx.execute(
            "INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface, history_disposition)
             VALUES(?1, ?2, ?3, ?4, 'served_task', 0)",
            rusqlite::params![
                locator.identity.attempt_id.as_str(),
                locator.identity.execution_id.as_str(),
                i64::from(locator.identity.ordinal),
                task.as_str()
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let changed = tx
            .execute(
                "INSERT INTO task_attempt_locators(task_id, locator_json) VALUES(?1, ?2)",
                rusqlite::params![task.as_str(), json],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        tx.commit().map_err(|_| BridgeError::StoreFailure)
    }

    async fn mark_attempt_telemetry_unavailable(
        &self,
        task: &TaskId,
        attempt: &bridge_core::ids::AttemptId,
        reason: bridge_core::workflow_history::LedgerUnavailableReason,
    ) -> Result<(), BridgeError> {
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        settle_served_attempt_unavailable(&tx, task, attempt, reason)
            .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)
    }

    async fn get_attempt_locator(
        &self,
        task: &TaskId,
    ) -> Result<Option<bridge_core::task_store::TaskAttemptLocator>, BridgeError> {
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let json: Option<String> = conn
            .query_row(
                "SELECT locator_json FROM task_attempt_locators WHERE task_id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        json.map(|value| serde_json::from_str(&value).map_err(|_| BridgeError::StoreFailure))
            .transpose()
    }

    async fn terminal_attempts_with_telemetry_markers(
        &self,
    ) -> Result<Vec<bridge_core::ids::AttemptId>, BridgeError> {
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let mut statement = conn
            .prepare(
                "SELECT t.id, l.locator_json
                 FROM tasks t
                 JOIN task_attempt_locators l ON l.task_id=t.id
                 WHERE t.status IN ('completed','failed','canceled','interrupted')
                   AND t.terminal_projection_ready=1
                 ORDER BY t.id",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut attempts = Vec::new();
        for row in rows {
            let (task_id, locator_json) = row.map_err(|_| BridgeError::StoreFailure)?;
            let task = TaskId::parse(task_id).map_err(|_| BridgeError::StoreFailure)?;
            let locator: bridge_core::task_store::TaskAttemptLocator =
                serde_json::from_str(&locator_json).map_err(|_| BridgeError::StoreFailure)?;
            if !locator.belongs_to(&task) {
                return Err(BridgeError::StoreFailure);
            }
            if locator.telemetry_unavailable.is_some() {
                attempts.push(locator.identity.attempt_id);
            }
        }
        Ok(attempts)
    }

    async fn get(
        &self,
        id: &TaskId,
    ) -> Result<Option<bridge_core::task_store::TaskRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, status, result, error, created_ms, updated_ms,
                        last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                        batch_id, item_id, artifacts_purged_at, terminal_projection_ready
                 FROM tasks WHERE id=?1",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![id.as_str()])
            .map_err(|_| BridgeError::StoreFailure)?;
        match rows.next().map_err(|_| BridgeError::StoreFailure)? {
            None => Ok(None),
            Some(row) => {
                let task = row_to_task(row)?;
                Ok(Some(project_task_record(
                    task,
                    row.get(15).map_err(|_| BridgeError::StoreFailure)?,
                )?))
            }
        }
    }

    async fn list(
        &self,
        limit: usize,
    ) -> Result<Vec<bridge_core::task_store::TaskRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, status, result, error, created_ms, updated_ms,
                        last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                        batch_id, item_id, artifacts_purged_at, terminal_projection_ready
                 FROM tasks ORDER BY updated_ms DESC LIMIT ?1",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![limit as i64])
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            let task = row_to_task(row)?;
            out.push(project_task_record(
                task,
                row.get(15).map_err(|_| BridgeError::StoreFailure)?,
            )?);
        }
        Ok(out)
    }

    async fn sweep_interrupted(&self, updated_ms: i64) -> Result<u64, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE tasks SET status='interrupted', error='interrupted (serve restarted)', updated_ms=?1
                 WHERE status='working'",
                rusqlite::params![durable_retention_ms(updated_ms)],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(n as u64)
    }
    async fn cancel_if_working(&self, id: &TaskId, updated_ms: i64) -> Result<bool, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE tasks SET status='canceled', updated_ms=?1 WHERE id=?2 AND status='working'",
                rusqlite::params![durable_retention_ms(updated_ms), id.as_str()],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(n > 0)
    }
    async fn put_node_checkpoint(
        &self,
        task: &TaskId,
        node: &NodeId,
        output: &str,
        ok: bool,
        ts: i64,
    ) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let artifact_ms = durable_retention_ms((self.now_ms)());
        if bump_last_artifact_sql(&tx, task, artifact_ms)? == 0 {
            return Err(BridgeError::StoreFailure);
        }
        tx.execute(
            "INSERT INTO task_node_checkpoints(task_id, node_id, output, ok, ts)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![task.as_str(), node.as_str(), output, ok as i64, ts],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn node_checkpoints(
        &self,
        task: &TaskId,
    ) -> Result<
        Vec<(
            NodeId,
            String,
            bool,
            Option<bridge_core::orch::UsageSnapshot>,
        )>,
        BridgeError,
    > {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT node_id, output, ok, usage_json FROM task_node_checkpoints WHERE task_id=?1",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![task.as_str()])
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            let node_s: String = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
            let output: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
            let ok_i: i64 = row.get(2).map_err(|_| BridgeError::StoreFailure)?;
            let usage_s: Option<String> = row.get(3).map_err(|_| BridgeError::StoreFailure)?;
            let usage = usage_s
                .map(|s| serde_json::from_str::<bridge_core::orch::UsageSnapshot>(&s))
                .transpose()
                .map_err(|_| BridgeError::StoreFailure)?;
            let node = NodeId::parse(node_s).map_err(|_| BridgeError::StoreFailure)?;
            out.push((node, output, ok_i != 0, usage));
        }
        Ok(out)
    }

    async fn claim_resume_attempt(
        &self,
        task: &TaskId,
        cap: u32,
        now_ms: i64,
    ) -> Result<bridge_core::task_store::ResumeClaim, BridgeError> {
        use bridge_core::task_store::ResumeClaim;
        let conn = self.conn.lock().unwrap();
        // `new_unchecked` takes `&Connection`; the enclosing mutex serializes transactions.
        let tx = immediate_transaction(&conn)?;
        let current: Option<i64> = tx
            .query_row(
                "SELECT resume_attempts FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let current = current.ok_or(BridgeError::StoreFailure)?;
        if current >= cap as i64 {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(ResumeClaim::Exhausted);
        }
        let new_val = current + 1;
        tx.execute(
            "UPDATE tasks SET resume_attempts=?1, last_resume_ms=?2 WHERE id=?3",
            rusqlite::params![new_val, now_ms, task.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(ResumeClaim::Resumable {
            attempt: new_val as u32,
        })
    }

    async fn claim_resume_attempt_with_locator(
        &self,
        task: &TaskId,
        cap: u32,
        now_ms: i64,
        expected: &bridge_core::task_store::TaskAttemptLocator,
        next: &bridge_core::task_store::TaskAttemptLocator,
    ) -> Result<bridge_core::task_store::ResumeClaim, BridgeError> {
        self.claim_resume_attempt_with_locator_inner(task, cap, now_ms, expected, next, None)
    }
    async fn claim_recovery_attempt(
        &self,
        observed: &bridge_core::task_store::TaskRecord,
        cap: u32,
        now_ms: i64,
        expected: &bridge_core::task_store::TaskAttemptLocator,
        next: &bridge_core::task_store::TaskAttemptLocator,
    ) -> Result<bridge_core::task_store::ResumeClaim, BridgeError> {
        if observed.status != bridge_core::task_store::TaskRecordStatus::Working {
            return Err(BridgeError::StoreFailure);
        }
        let _boot = self.recovery.boot.lock().await;
        self.claim_resume_attempt_with_locator_inner(
            &observed.id,
            cap,
            now_ms,
            expected,
            next,
            Some(observed.resume_attempts),
        )
    }

    async fn working_tasks(&self) -> Result<Vec<bridge_core::task_store::TaskRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, status, result, error, created_ms, updated_ms,
                        last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                        batch_id, item_id, artifacts_purged_at
                 FROM tasks WHERE status='working'",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt.query([]).map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            out.push(row_to_task(row)?);
        }
        Ok(out)
    }

    async fn upsert_turn_finished(
        &self,
        row: &bridge_core::task_store::TurnLogFinished,
    ) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let artifact_ms = durable_retention_ms((self.now_ms)());
        if let Some(task) = row.ctx.task_id.as_ref() {
            let _ = bump_last_artifact_sql(&tx, task, artifact_ms)?;
        }
        let (outcome, failure_class) =
            bridge_core::task_store::turn_log_outcome_strings(&row.outcome);
        tx.execute(
            "INSERT INTO turn_log(
                turn_id, session_id, task_id, workflow, node, attempt, agent, model, effort, mode,
                prompt_id, started_ms, completed_ms, latency_ms, ttft_ms, outcome, failure_class,
                traceparent, usage_finalization_kind
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, 'pending')
             ON CONFLICT(turn_id) DO UPDATE SET
                session_id=excluded.session_id,
                task_id=excluded.task_id,
                workflow=excluded.workflow,
                node=excluded.node,
                attempt=excluded.attempt,
                agent=excluded.agent,
                model=excluded.model,
                effort=excluded.effort,
                mode=excluded.mode,
                prompt_id=excluded.prompt_id,
                started_ms=excluded.started_ms,
                completed_ms=excluded.completed_ms,
                latency_ms=excluded.latency_ms,
                ttft_ms=excluded.ttft_ms,
                outcome=excluded.outcome,
                failure_class=excluded.failure_class,
                traceparent=excluded.traceparent",
            rusqlite::params![
                row.ctx.turn_id.as_str(),
                row.ctx.session_id.as_str(),
                row.ctx.task_id.as_ref().map(|t| t.as_str()),
                row.ctx.workflow,
                row.ctx.node,
                row.ctx.attempt as i64,
                row.ctx.agent,
                row.ctx.model,
                row.ctx.effort,
                row.ctx.mode,
                row.ctx.prompt_id,
                row.started_ms,
                row.completed_ms,
                row.latency.as_millis() as i64,
                row.ttft.map(|d| d.as_millis() as i64),
                outcome,
                failure_class,
                traceparent_to_string(&row.ctx.traceparent),
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn finalize_turn_usage(
        &self,
        row: &bridge_core::task_store::TurnLogFinalized,
    ) -> Result<(), BridgeError> {
        use bridge_core::task_store::TurnUsageFinalization;

        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let persistence_ms = durable_retention_ms((self.now_ms)());
        let (expected_kind, n) = match &row.finalization {
            TurnUsageFinalization::Usage(usage) => {
                let term = usage.terminal.as_ref();
                let cost = usage.cost.as_ref();
                let n = tx
                    .execute(
                        "UPDATE turn_log SET
                            input_tokens=COALESCE(?2, input_tokens),
                            output_tokens=COALESCE(?3, output_tokens),
                            thought_tokens=COALESCE(?4, thought_tokens),
                            cached_read_tokens=COALESCE(?5, cached_read_tokens),
                            cached_write_tokens=COALESCE(?6, cached_write_tokens),
                            cost_amount=COALESCE(?7, cost_amount),
                            cost_currency=COALESCE(?8, cost_currency),
                            usage_finalized_ms=?9,
                            usage_finalization_kind='usage',
                            total_tokens=COALESCE(?10, total_tokens)
                         WHERE turn_id=?1
                           AND completed_ms IS NOT NULL
                           AND usage_finalized_ms IS NULL",
                        rusqlite::params![
                            row.ctx.turn_id.as_str(),
                            term.and_then(|t| t.input_tokens).map(|v| v as i64),
                            term.and_then(|t| t.output_tokens).map(|v| v as i64),
                            term.and_then(|t| t.thought_tokens).map(|v| v as i64),
                            term.and_then(|t| t.cached_read_tokens).map(|v| v as i64),
                            term.and_then(|t| t.cached_write_tokens).map(|v| v as i64),
                            cost.map(|c| c.amount),
                            cost.map(|c| c.currency.as_str()),
                            persistence_ms,
                            term.map(|t| t.total_tokens as i64),
                        ],
                    )
                    .map_err(|_| BridgeError::StoreFailure)?;
                ("usage", n)
            }
            TurnUsageFinalization::NoUsage => {
                let n = tx
                    .execute(
                        "UPDATE turn_log SET
                            usage_finalized_ms=?2,
                            usage_finalization_kind='no_usage'
                         WHERE turn_id=?1
                           AND completed_ms IS NOT NULL
                           AND usage_finalized_ms IS NULL
                           AND total_tokens IS NULL
                           AND input_tokens IS NULL
                           AND output_tokens IS NULL
                           AND thought_tokens IS NULL
                           AND cached_read_tokens IS NULL
                           AND cached_write_tokens IS NULL
                           AND cost_amount IS NULL
                           AND cost_currency IS NULL",
                        rusqlite::params![row.ctx.turn_id.as_str(), persistence_ms],
                    )
                    .map_err(|_| BridgeError::StoreFailure)?;
                ("no_usage", n)
            }
        };

        if n == 0 {
            let current: Option<String> = tx
                .query_row(
                    "SELECT usage_finalization_kind FROM turn_log
                     WHERE turn_id=?1 AND usage_finalized_ms IS NOT NULL",
                    rusqlite::params![row.ctx.turn_id.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|_| BridgeError::StoreFailure)?;
            if current.as_deref() == Some(expected_kind) {
                tx.commit().map_err(|_| BridgeError::StoreFailure)?;
                return Ok(());
            }
            return Err(BridgeError::StoreFailure);
        }

        let task_id: Option<String> = tx
            .query_row(
                "SELECT task_id FROM turn_log WHERE turn_id=?1",
                rusqlite::params![row.ctx.turn_id.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?
            .flatten();
        if let Some(task_id) = task_id {
            let task = TaskId::parse(task_id).map_err(|_| BridgeError::StoreFailure)?;
            let _ = bump_last_artifact_sql(&tx, &task, persistence_ms)?;
        }
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn turn_log_rows(&self) -> Result<Vec<bridge_core::task_store::TurnLogRow>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let sql = format!("{TURN_LOG_SELECT} ORDER BY turn_id");
        let mut stmt = conn.prepare(&sql).map_err(|_| BridgeError::StoreFailure)?;
        let rows = stmt
            .query_map([], row_to_turn_log_row)
            .map_err(|_| BridgeError::StoreFailure)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(rows)
    }

    async fn turn_log_row(
        &self,
        turn_id: &bridge_core::ids::TurnId,
    ) -> Result<Option<bridge_core::task_store::TurnLogRow>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let sql = format!("{TURN_LOG_SELECT} WHERE turn_id=?1");
        conn.query_row(
            &sql,
            rusqlite::params![turn_id.as_str()],
            row_to_turn_log_row,
        )
        .optional()
        .map_err(|_| BridgeError::StoreFailure)
    }

    async fn turn_log_rows_for_task(
        &self,
        task: &TaskId,
        limit: usize,
    ) -> Result<Vec<bridge_core::task_store::TurnLogRow>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let sql =
            format!("{TURN_LOG_SELECT} WHERE task_id=?1 ORDER BY completed_ms, turn_id LIMIT ?2");
        let mut stmt = conn.prepare(&sql).map_err(|_| BridgeError::StoreFailure)?;
        let rows = stmt
            .query_map(
                rusqlite::params![task.as_str(), limit as i64],
                row_to_turn_log_row,
            )
            .map_err(|_| BridgeError::StoreFailure)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(rows)
    }

    async fn turn_log_usage_for_task(
        &self,
        task: &TaskId,
    ) -> Result<Option<bridge_core::task_store::TaskUsageAgg>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let (
            rows,
            input_tokens,
            output_tokens,
            thought_tokens,
            cached_read_tokens,
            cached_write_tokens,
            sum_cost_amount,
            distinct_currency_count,
            min_cost_currency,
            at_ms,
            total_tokens,
        ): (
            i64,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<f64>,
            i64,
            Option<String>,
            Option<i64>,
            Option<i64>,
        ) = conn
            .query_row(
                "SELECT COUNT(*),
                    CASE WHEN COUNT(input_tokens) = COUNT(*) THEN SUM(input_tokens) ELSE NULL END,
                    CASE WHEN COUNT(output_tokens) = COUNT(*) THEN SUM(output_tokens) ELSE NULL END,
                    SUM(thought_tokens),
                    SUM(cached_read_tokens),
                    SUM(cached_write_tokens),
                    SUM(cost_amount),
                    COUNT(DISTINCT cost_currency),
                    MIN(cost_currency),
                    MAX(completed_ms),
                    SUM(COALESCE(total_tokens,
                        CASE WHEN input_tokens IS NOT NULL OR output_tokens IS NOT NULL
                             THEN COALESCE(input_tokens, 0) + COALESCE(output_tokens, 0)
                             ELSE NULL END))
             FROM turn_log WHERE task_id=?1",
                rusqlite::params![task.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                    ))
                },
            )
            .map_err(|_| BridgeError::StoreFailure)?;

        if rows == 0 {
            return Ok(None);
        }

        let cost = if distinct_currency_count == 1 {
            match (sum_cost_amount, min_cost_currency) {
                (Some(amount), Some(currency)) => {
                    Some(bridge_core::orch::UsageCost { amount, currency })
                }
                _ => None,
            }
        } else {
            None
        };

        Ok(Some(bridge_core::task_store::TaskUsageAgg {
            rows: rows as u64,
            total_tokens: total_tokens.map(|v| v as u64),
            input_tokens: input_tokens.map(|v| v as u64),
            output_tokens: output_tokens.map(|v| v as u64),
            thought_tokens: thought_tokens.map(|v| v as u64),
            cached_read_tokens: cached_read_tokens.map(|v| v as u64),
            cached_write_tokens: cached_write_tokens.map(|v| v as u64),
            cost,
            at_ms: at_ms.unwrap_or(0),
        }))
    }

    async fn latest_turn_log_row_for_session(
        &self,
        session: &bridge_core::ids::ContextId,
    ) -> Result<Option<bridge_core::task_store::TurnLogRow>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let sql = format!(
            "{TURN_LOG_SELECT} WHERE session_id=?1 ORDER BY completed_ms DESC, turn_id DESC LIMIT 1"
        );
        conn.query_row(
            &sql,
            rusqlite::params![session.as_str()],
            row_to_turn_log_row,
        )
        .optional()
        .map_err(|_| BridgeError::StoreFailure)
    }

    async fn create_batch(
        &self,
        rec: &bridge_core::task_store::BatchRecord,
    ) -> Result<(), BridgeError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO batch(id, workflow, concurrency, total, status, items_json, error,
                               created_ms, updated_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                rec.id.as_str(),
                rec.workflow,
                rec.concurrency as i64,
                rec.total as i64,
                batch_status_as_str(rec.status),
                rec.items_json,
                rec.error,
                rec.created_ms,
                rec.updated_ms
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn get_batch(
        &self,
        id: &bridge_core::ids::BatchId,
    ) -> Result<Option<bridge_core::task_store::BatchRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, concurrency, total, status, items_json, error,
                        created_ms, updated_ms
                 FROM batch WHERE id=?1",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![id.as_str()])
            .map_err(|_| BridgeError::StoreFailure)?;
        match rows.next().map_err(|_| BridgeError::StoreFailure)? {
            None => Ok(None),
            Some(row) => Ok(Some(row_to_batch(row)?)),
        }
    }

    async fn list_batches(
        &self,
        limit: usize,
    ) -> Result<Vec<bridge_core::task_store::BatchRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, concurrency, total, status, items_json, error,
                        created_ms, updated_ms
                 FROM batch ORDER BY updated_ms DESC LIMIT ?1",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![limit as i64])
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            out.push(row_to_batch(row)?);
        }
        Ok(out)
    }

    async fn active_batches(
        &self,
    ) -> Result<Vec<bridge_core::task_store::BatchRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, concurrency, total, status, items_json, error,
                        created_ms, updated_ms
                 FROM batch WHERE status IN ('working','canceling')",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt.query([]).map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            out.push(row_to_batch(row)?);
        }
        Ok(out)
    }

    async fn batch_children(
        &self,
        id: &bridge_core::ids::BatchId,
    ) -> Result<Vec<bridge_core::task_store::TaskRecord>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, workflow, status, result, error, created_ms, updated_ms,
                        last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                        batch_id, item_id, artifacts_purged_at, terminal_projection_ready
                 FROM tasks WHERE batch_id=?1",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![id.as_str()])
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            let task = row_to_task(row)?;
            out.push(project_task_record(
                task,
                row.get(15).map_err(|_| BridgeError::StoreFailure)?,
            )?);
        }
        Ok(out)
    }

    async fn claim_batch_child(
        &self,
        batch: &bridge_core::ids::BatchId,
        item: &str,
        rec: &bridge_core::task_store::TaskRecord,
    ) -> Result<bridge_core::task_store::ChildClaim, BridgeError> {
        use bridge_core::task_store::{ChildClaim, TaskRecordStatus};

        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|_| BridgeError::StoreFailure)?;
        let result = (|| -> rusqlite::Result<ChildClaim> {
            let existing: Option<(String, String)> = conn
                .query_row(
                    "SELECT id, status FROM tasks WHERE batch_id=?1 AND item_id=?2",
                    rusqlite::params![batch.as_str(), item],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((_id, status)) = existing {
                conn.execute_batch("COMMIT;")?;
                return Ok(if status == TaskRecordStatus::Working.as_str() {
                    ChildClaim::ExistingWorking
                } else {
                    ChildClaim::ExistingTerminal
                });
            }

            conn.execute(
                "INSERT INTO tasks(id, workflow, status, result, error, created_ms, updated_ms,
                                   last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                                   journal_complete_from_birth, batch_id, item_id, artifacts_purged_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, ?14, ?15)",
                rusqlite::params![
                    rec.id.as_str(),
                    rec.workflow,
                    TaskRecordStatus::Working.as_str(),
                    rec.result,
                    rec.error,
                    rec.created_ms,
                    rec.updated_ms,
                    rec.last_artifact_ms,
                    rec.input,
                    rec.workflow_spec_json,
                    rec.resume_attempts as i64,
                    rec.session_cwd,
                    batch.as_str(),
                    item,
                    rec.artifacts_purged_at
                ],
            )?;
            conn.execute_batch("COMMIT;")?;
            Ok(ChildClaim::Created)
        })();

        match result {
            Ok(claim) => Ok(claim),
            Err(_) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(BridgeError::StoreFailure)
            }
        }
    }

    async fn claim_batch_child_with_locator(
        &self,
        batch: &bridge_core::ids::BatchId,
        item: &str,
        rec: &bridge_core::task_store::TaskRecord,
        locator: &bridge_core::task_store::TaskAttemptLocator,
    ) -> Result<bridge_core::task_store::ChildClaim, BridgeError> {
        use bridge_core::task_store::{ChildClaim, TaskRecordStatus};
        if !locator.belongs_to(&rec.id) {
            return Err(BridgeError::StoreFailure);
        }
        let locator_json = serde_json::to_string(locator).map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT status FROM tasks WHERE batch_id=?1 AND item_id=?2",
                rusqlite::params![batch.as_str(), item],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        if let Some(status) = existing {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(if status == TaskRecordStatus::Working.as_str() {
                ChildClaim::ExistingWorking
            } else {
                ChildClaim::ExistingTerminal
            });
        }
        tx.execute(
            "INSERT INTO tasks(id, workflow, status, result, error, created_ms, updated_ms,
                               last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                               journal_complete_from_birth, batch_id, item_id, artifacts_purged_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, ?14, ?15)",
            rusqlite::params![
                rec.id.as_str(),
                rec.workflow,
                TaskRecordStatus::Working.as_str(),
                rec.result,
                rec.error,
                rec.created_ms,
                rec.updated_ms,
                rec.last_artifact_ms,
                rec.input,
                rec.workflow_spec_json,
                i64::from(rec.resume_attempts),
                rec.session_cwd,
                batch.as_str(),
                item,
                rec.artifacts_purged_at
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO attempt_identities(
                 attempt_id, execution_id, ordinal, task_id, owner_surface, history_disposition)
             VALUES(?1, ?2, ?3, ?4, 'served_task', 0)",
            rusqlite::params![
                locator.identity.attempt_id.as_str(),
                locator.identity.execution_id.as_str(),
                i64::from(locator.identity.ordinal),
                rec.id.as_str()
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO task_attempt_locators(task_id, locator_json) VALUES(?1, ?2)",
            rusqlite::params![rec.id.as_str(), locator_json],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(ChildClaim::Created)
    }

    async fn cancel_batch_if_working(
        &self,
        id: &bridge_core::ids::BatchId,
        ts: i64,
    ) -> Result<bool, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE batch SET status='canceling', updated_ms=?1
                 WHERE id=?2 AND status='working'",
                rusqlite::params![durable_retention_ms(ts), id.as_str()],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(n > 0)
    }

    async fn settle_batch_if_status(
        &self,
        id: &bridge_core::ids::BatchId,
        expect: bridge_core::task_store::BatchStatus,
        new: bridge_core::task_store::BatchStatus,
        ts: i64,
    ) -> Result<bool, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE batch SET status=?1, updated_ms=?2 WHERE id=?3 AND status=?4",
                rusqlite::params![
                    batch_status_as_str(new),
                    durable_retention_ms(ts),
                    id.as_str(),
                    batch_status_as_str(expect)
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(n > 0)
    }

    async fn fail_batch_if_status(
        &self,
        id: &bridge_core::ids::BatchId,
        expect: bridge_core::task_store::BatchStatus,
        error: &str,
        ts: i64,
    ) -> Result<bool, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE batch SET status='failed', error=?1, updated_ms=?2
                 WHERE id=?3 AND status=?4",
                rusqlite::params![
                    error,
                    durable_retention_ms(ts),
                    id.as_str(),
                    batch_status_as_str(expect)
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        Ok(n > 0)
    }

    async fn record_node_started(
        &self,
        task: &TaskId,
        node: &NodeId,
        operation_id: &OperationId,
        ts: i64,
    ) -> Result<i64, BridgeError> {
        self.record_node_started_with_selection(task, node, operation_id, ts, None)
            .await
    }

    async fn record_node_started_with_selection(
        &self,
        task: &TaskId,
        node: &NodeId,
        operation_id: &OperationId,
        ts: i64,
        selection: Option<&bridge_core::domain::EffectiveConfig>,
    ) -> Result<i64, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        // Allocate seq by bumping last_event_seq.
        let n = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq = last_event_seq + 1,
                    last_artifact_ms = CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END
                 WHERE id=?1",
                rusqlite::params![task.as_str(), durable_retention_ms((self.now_ms)())],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if n == 0 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        // Upsert start row — resume re-emits are allowed.
        tx.execute(
            "INSERT INTO task_node_starts(task_id, node_id, seq, ts)
             VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(task_id, node_id) DO UPDATE SET seq=excluded.seq, ts=excluded.ts",
            rusqlite::params![task.as_str(), node.as_str(), seq, ts],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: bridge_core::orch::OrchEventKind::NodeStarted {
                node: node.as_str().to_string(),
                selection: selection.cloned(),
            },
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    #[allow(clippy::too_many_arguments)]
    async fn put_node_checkpoint_sequenced(
        &self,
        task: &TaskId,
        node: &NodeId,
        operation_id: &OperationId,
        output: &str,
        ok: bool,
        ts: i64,
        usage: Option<&bridge_core::orch::UsageSnapshot>,
    ) -> Result<i64, BridgeError> {
        let usage_json = usage
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        // Allocate seq.
        let n = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq = last_event_seq + 1,
                    last_artifact_ms = CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END
                 WHERE id=?1",
                rusqlite::params![task.as_str(), durable_retention_ms((self.now_ms)())],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if n == 0 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        // Plain INSERT (write-once per W3b; PK enforces uniqueness).
        tx.execute(
            "INSERT INTO task_node_checkpoints(task_id, node_id, output, ok, ts, seq, usage_json)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                task.as_str(),
                node.as_str(),
                output,
                ok as i64,
                ts,
                seq,
                usage_json
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        // Remove the start row — the node is no longer in-progress.
        tx.execute(
            "DELETE FROM task_node_starts WHERE task_id=?1 AND node_id=?2",
            rusqlite::params![task.as_str(), node.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: bridge_core::orch::OrchEventKind::NodeFinished {
                node: node.as_str().to_string(),
                ok,
                output: output.to_string(),
                usage: usage.cloned(),
                terminal_json: None,
                policy_trigger_json: None,
            },
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    async fn complete_candidate_v1(
        &self,
        task: &TaskId,
        node: &NodeId,
        expected: &bridge_core::task_store::CandidateProgressV1,
        next: &bridge_core::task_store::CandidateProgressV1,
        operation: &OperationId,
        ts: i64,
    ) -> Result<bridge_core::task_store::CandidatePublicationV1, BridgeError> {
        self.complete_candidate_v2(task, node, expected, next, operation, ts, None, None)
            .await
    }

    async fn complete_candidate_v2(
        &self,
        task: &TaskId,
        node: &NodeId,
        expected: &bridge_core::task_store::CandidateProgressV1,
        next: &bridge_core::task_store::CandidateProgressV1,
        operation: &OperationId,
        ts: i64,
        terminal_json: Option<&str>,
        policy_trigger_json: Option<&str>,
    ) -> Result<bridge_core::task_store::CandidatePublicationV1, BridgeError> {
        use bridge_core::task_store::CandidatePublicationV1;
        next.validate()?;
        let output = next
            .terminal
            .as_ref()
            .ok_or(BridgeError::InvalidStateTransition)?;
        let bytes = serde_json::to_string(next).map_err(|_| BridgeError::StoreFailure)?;
        self.with_usage_conn(|usage| {
            let usage = immediate_transaction(usage)?;
            let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
            let tx = immediate_transaction(&conn)?;
            let stored: String = tx.query_row(
                "SELECT progress_json FROM task_candidate_progress_v1 WHERE task_id=?1 AND node_id=?2",
                rusqlite::params![task.as_str(), node.as_str()], |r| r.get(0),
            ).map_err(|_| BridgeError::StoreFailure)?;
            let old = serde_json::from_str(&stored).map_err(|_| BridgeError::StoreFailure)?;
            candidate_evidence_v1(&tx, &usage, task, node, &old)?;
            let usage_json = output.usage.as_ref().map(serde_json::to_string).transpose()
                .map_err(|_| BridgeError::StoreFailure)?;
            if old == *next {
                prepare_checkpoint_v2(&tx, task, node, &output.output, output.ok,
                    usage_json.as_deref(), terminal_json, policy_trigger_json)?
                    .ok_or(BridgeError::StoreFailure)?;
                return Ok(CandidatePublicationV1::Replayed);
            }
            if old != *expected { return Err(BridgeError::InvalidStateTransition); }
            next.follows(&old)?;
            if next.visits != expected.visits { return Err(BridgeError::InvalidStateTransition); }
            if prepare_checkpoint_v2(&tx, task, node, &output.output, output.ok,
                usage_json.as_deref(), terminal_json, policy_trigger_json)?.is_some() {
                return Err(BridgeError::InvalidStateTransition);
            }
            let seq: i64 = tx.query_row(
                "UPDATE tasks SET last_event_seq=last_event_seq+1,
                 last_artifact_ms=MAX(COALESCE(last_artifact_ms,?2),?2) WHERE id=?1 RETURNING last_event_seq",
                rusqlite::params![task.as_str(), durable_retention_ms((self.now_ms)())], |r| r.get(0),
            ).map_err(|_| BridgeError::StoreFailure)?;
            tx.execute(
                "INSERT INTO task_node_checkpoints(task_id,node_id,output,ok,ts,seq,usage_json,terminal_json,policy_trigger_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                rusqlite::params![task.as_str(),node.as_str(),output.output,i64::from(output.ok),ts,seq,usage_json,terminal_json,policy_trigger_json],
            ).map_err(|_| BridgeError::StoreFailure)?;
            tx.execute("DELETE FROM task_node_starts WHERE task_id=?1 AND node_id=?2",
                rusqlite::params![task.as_str(),node.as_str()]).map_err(|_| BridgeError::StoreFailure)?;
            insert_journal_event(&tx, task, &bridge_core::orch::OrchEvent {
                v: bridge_core::orch::ORCH_V, seq, ts_ms: ts, operation_id: operation.clone(),
                session: None, source: None,
                kind: bridge_core::orch::OrchEventKind::NodeFinished {
                    node: node.as_str().into(), ok: output.ok, output: output.output.clone(),
                    usage: output.usage.clone(), terminal_json: terminal_json.map(str::to_owned),
                    policy_trigger_json: policy_trigger_json.map(str::to_owned),
                },
            })?;
            tx.execute("UPDATE task_candidate_progress_v1 SET progress_json=?3 WHERE task_id=?1 AND node_id=?2",
                rusqlite::params![task.as_str(),node.as_str(),bytes]).map_err(|_| BridgeError::StoreFailure)?;
            candidate_evidence_v1(&tx, &usage, task, node, next)?;
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            Ok(CandidatePublicationV1::Applied)
        })
    }

    async fn candidate_progress_v1(
        &self,
        task: &TaskId,
        node: &NodeId,
    ) -> Result<Option<bridge_core::task_store::CandidateProgressV1>, BridgeError> {
        // Do not initialize accounting or add fields/rows for absent chains.
        let present: bool = self.conn.lock().unwrap().query_row(
            "SELECT EXISTS(SELECT 1 FROM task_candidate_progress_v1 WHERE task_id=?1 AND node_id=?2)",
            rusqlite::params![task.as_str(), node.as_str()], |r| r.get(0),
        ).map_err(|_| BridgeError::StoreFailure)?;
        if !present {
            return Ok(None);
        }
        self.with_usage_conn(|usage| {
            let usage = immediate_transaction(usage)?;
            let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
            let tx = immediate_transaction(&conn)?;
            let json: String = tx.query_row(
                "SELECT progress_json FROM task_candidate_progress_v1 WHERE task_id=?1 AND node_id=?2",
                rusqlite::params![task.as_str(), node.as_str()], |r| r.get(0),
            ).map_err(|_| BridgeError::StoreFailure)?;
            let progress = serde_json::from_str(&json).map_err(|_| BridgeError::StoreFailure)?;
            candidate_evidence_v1(&tx, &usage, task, node, &progress)?;
            Ok(Some(progress))
        })
    }

    async fn put_candidate_progress_v1(
        &self,
        task: &TaskId,
        node: &NodeId,
        expected: Option<&bridge_core::task_store::CandidateProgressV1>,
        next: &bridge_core::task_store::CandidateProgressV1,
    ) -> Result<bridge_core::task_store::CandidatePublicationV1, BridgeError> {
        use bridge_core::task_store::CandidatePublicationV1;
        next.validate()?;
        let encode = |value| serde_json::to_string(value).map_err(|_| BridgeError::StoreFailure);
        let bytes = encode(next)?;
        let expected = expected.map(encode).transpose()?;
        let publication = self.with_usage_conn(|usage| {
            let usage = immediate_transaction(usage)?;
            let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
            let tx = immediate_transaction(&conn)?;
            let old: Option<String> = tx.query_row(
                "SELECT progress_json FROM task_candidate_progress_v1 WHERE task_id=?1 AND node_id=?2",
                rusqlite::params![task.as_str(), node.as_str()], |row| row.get(0),
            ).optional().map_err(|_| BridgeError::StoreFailure)?;
            if old.as_ref() == Some(&bytes) { return Ok(CandidatePublicationV1::Replayed); }
            if old != expected { return Err(BridgeError::InvalidStateTransition); }
            if let Some(old) = old {
                let old = serde_json::from_str(&old).map_err(|_| BridgeError::StoreFailure)?;
                next.follows(&old)?;
                if next.visits.len() > old.visits.len() {
                    let current = candidate_evidence_v1(&tx, &usage, task, node, &old)?;
                    if next.visits.last().unwrap().owner != current {
                        return Err(BridgeError::InvalidStateTransition);
                    }
                }
            } else if !next.visits.is_empty() || next.terminal.is_some() {
                return Err(BridgeError::InvalidStateTransition);
            }
            tx.execute(
                "INSERT INTO task_candidate_progress_v1(task_id,node_id,progress_json) VALUES(?1,?2,?3)
                ON CONFLICT(task_id,node_id) DO UPDATE SET progress_json=excluded.progress_json",
                rusqlite::params![task.as_str(), node.as_str(), bytes],
            ).map_err(|_| BridgeError::StoreFailure)?;
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            Ok(CandidatePublicationV1::Applied)
        })?;
        // Integration tests drop the consumer runtime at this durable boundary,
        // after releasing both transactions and before preparing another visit.
        #[cfg(feature = "recovery-test-hooks")]
        if publication == CandidatePublicationV1::Applied
            && next.visits.last().is_some_and(|v| v.rejection.is_some())
        {
            if let Some(reached) = self.pause_after_rejection.get() {
                reached.notify_one();
                std::future::pending::<()>().await;
            }
        }
        Ok(publication)
    }

    #[allow(clippy::too_many_arguments)]
    async fn put_node_checkpoint_sequenced_v2(
        &self,
        task: &TaskId,
        node: &NodeId,
        operation_id: &OperationId,
        output: &str,
        ok: bool,
        ts: i64,
        usage: Option<&bridge_core::orch::UsageSnapshot>,
        terminal_json: &str,
        policy_trigger_json: Option<&str>,
    ) -> Result<i64, BridgeError> {
        let usage_json = usage
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        if let Some(seq) = prepare_checkpoint_v2(
            &tx,
            task,
            node,
            output,
            ok,
            usage_json.as_deref(),
            Some(terminal_json),
            policy_trigger_json,
        )? {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(seq);
        }
        let changed = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq = last_event_seq + 1,
                    last_artifact_ms = CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END
                 WHERE id=?1",
                rusqlite::params![task.as_str(), durable_retention_ms((self.now_ms)())],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "INSERT INTO task_node_checkpoints(
                 task_id, node_id, output, ok, ts, seq, usage_json, terminal_json,
                 policy_trigger_json)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                task.as_str(),
                node.as_str(),
                output,
                i64::from(ok),
                ts,
                seq,
                usage_json,
                terminal_json,
                policy_trigger_json
            ],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "DELETE FROM task_node_starts WHERE task_id=?1 AND node_id=?2",
            rusqlite::params![task.as_str(), node.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: bridge_core::orch::OrchEventKind::NodeFinished {
                node: node.as_str().to_string(),
                ok,
                output: output.to_string(),
                usage: usage.cloned(),
                terminal_json: Some(terminal_json.to_owned()),
                policy_trigger_json: policy_trigger_json.map(str::to_owned),
            },
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    async fn node_terminal_evidence(
        &self,
        task: &TaskId,
    ) -> Result<Vec<bridge_core::task_store::NodeTerminalEvidenceV1>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut statement = conn
            .prepare(
                "SELECT node_id, terminal_json FROM task_node_checkpoints
                 WHERE task_id=?1 AND terminal_json IS NOT NULL ORDER BY node_id",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let rows = statement
            .query_map(rusqlite::params![task.as_str()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| BridgeError::StoreFailure)?;
        rows.map(|row| {
            let (node, terminal_json) = row.map_err(|_| BridgeError::StoreFailure)?;
            Ok(bridge_core::task_store::NodeTerminalEvidenceV1 {
                node: NodeId::parse(node).map_err(|_| BridgeError::StoreFailure)?,
                terminal_json,
            })
        })
        .collect()
    }

    async fn reserve_node_terminal_rows_v3(
        &self,
        task: &TaskId,
        attempt: &AttemptId,
        reservation: &bridge_core::workflow_history::AttemptReservationV3,
    ) -> Result<(), BridgeError> {
        reservation
            .validate()
            .map_err(|_| BridgeError::StoreFailure)?;
        if reservation.reservation.task_id.as_ref() != Some(task)
            || reservation.reservation.identity.attempt_id != *attempt
        {
            return Err(BridgeError::StoreFailure);
        }
        let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
        let cleanup_rows = reservation
            .nodes
            .iter()
            .map(|node| {
                let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::pending(
                    node.resource_flight_id.clone(),
                );
                cleanup
                    .validate_for_attempt(attempt, &node.resource_flight_id)
                    .map_err(|_| BridgeError::StoreFailure)?;
                let cleanup_json = String::from_utf8(
                    cleanup
                        .encode_canonical()
                        .map_err(|_| BridgeError::StoreFailure)?,
                )
                .map_err(|_| BridgeError::StoreFailure)?;
                Ok::<_, BridgeError>((node.resource_flight_id.as_str().to_owned(), cleanup_json))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let task_exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        if task_exists != Some(1) {
            return Err(BridgeError::StoreFailure);
        }
        let existing: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM task_node_terminals_v3
                 WHERE task_id=?1 AND attempt_id=?2",
                rusqlite::params![task.as_str(), attempt.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if existing != 0 {
            return Err(BridgeError::StoreFailure);
        }
        for node in &reservation.nodes {
            let existing_flight: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM task_node_terminals_v3 WHERE resource_flight_id=?1 LIMIT 1",
                    rusqlite::params![node.resource_flight_id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|_| BridgeError::StoreFailure)?;
            if existing_flight.is_some() {
                return Err(BridgeError::StoreFailure);
            }
        }
        let mut insert = tx
            .prepare(
                "INSERT INTO task_node_terminals_v3(
                    task_id, attempt_id, node_id, resource_flight_id,
                    primary_json, cleanup_json, primary_seq, cleanup_seq
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL)",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        for (node, (flight, cleanup_json)) in reservation.nodes.iter().zip(&cleanup_rows) {
            let changed = insert
                .execute(rusqlite::params![
                    task.as_str(),
                    attempt.as_str(),
                    node.node.as_str(),
                    flight,
                    placeholder.as_str(),
                    cleanup_json
                ])
                .map_err(|_| BridgeError::StoreFailure)?;
            if changed != 1 {
                return Err(BridgeError::StoreFailure);
            }
        }
        drop(insert);
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(())
    }

    async fn put_node_primary_sequenced_v3(
        &self,
        task: &TaskId,
        attempt: &AttemptId,
        node: &NodeId,
        _operation_id: &OperationId,
        _ts: i64,
        primary_json: &str,
    ) -> Result<i64, BridgeError> {
        bridge_core::execution_policy::NodePrimaryRecordV3::decode_canonical(
            primary_json.as_bytes(),
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let persisted: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT primary_json, primary_seq FROM task_node_terminals_v3
                 WHERE task_id=?1 AND attempt_id=?2 AND node_id=?3",
                rusqlite::params![task.as_str(), attempt.as_str(), node.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let (persisted, persisted_seq) = persisted.ok_or(BridgeError::StoreFailure)?;
        let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
        if persisted == primary_json {
            let seq = persisted_seq.ok_or(BridgeError::StoreFailure)?;
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(seq);
        }
        if persisted != placeholder || persisted_seq.is_some() {
            return Err(BridgeError::StoreFailure);
        }
        let changed = tx
            .execute(
                "UPDATE tasks SET last_event_seq = last_event_seq + 1 WHERE id=?1",
                rusqlite::params![task.as_str()],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let changed = tx
            .execute(
                "UPDATE task_node_terminals_v3
                 SET primary_json=?4, primary_seq=?5
                 WHERE task_id=?1 AND attempt_id=?2 AND node_id=?3
                   AND primary_json=?6 AND primary_seq IS NULL",
                rusqlite::params![
                    task.as_str(),
                    attempt.as_str(),
                    node.as_str(),
                    primary_json,
                    seq,
                    placeholder
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    async fn settle_node_cleanup_sequenced_v3(
        &self,
        task: &TaskId,
        attempt: &AttemptId,
        node: &NodeId,
        _operation_id: &OperationId,
        _ts: i64,
        cleanup_json: &str,
    ) -> Result<i64, BridgeError> {
        let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
            cleanup_json.as_bytes(),
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        if cleanup.cleanup.is_pending() {
            return Err(BridgeError::StoreFailure);
        }
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let persisted: Option<(String, Option<i64>, String)> = tx
            .query_row(
                "SELECT cleanup_json, cleanup_seq, resource_flight_id
                 FROM task_node_terminals_v3
                 WHERE task_id=?1 AND attempt_id=?2 AND node_id=?3",
                rusqlite::params![task.as_str(), attempt.as_str(), node.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let (persisted, persisted_seq, resource_flight_id) =
            persisted.ok_or(BridgeError::StoreFailure)?;
        let resource_flight_id =
            bridge_core::resource_flight::ResourceFlightIdV1::parse(&resource_flight_id)
                .map_err(|_| BridgeError::StoreFailure)?;
        cleanup
            .validate_for_attempt(attempt, &resource_flight_id)
            .map_err(|_| BridgeError::StoreFailure)?;
        if persisted == cleanup_json {
            let seq = persisted_seq.ok_or(BridgeError::StoreFailure)?;
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(seq);
        }
        let persisted_cleanup =
            bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
                persisted.as_bytes(),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        persisted_cleanup
            .validate_for_attempt(attempt, &resource_flight_id)
            .map_err(|_| BridgeError::StoreFailure)?;
        if !persisted_cleanup.cleanup.is_pending() || persisted_seq.is_some() {
            return Err(BridgeError::StoreFailure);
        }
        let changed = tx
            .execute(
                "UPDATE tasks SET last_event_seq = last_event_seq + 1 WHERE id=?1",
                rusqlite::params![task.as_str()],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let changed = tx
            .execute(
                "UPDATE task_node_terminals_v3
                 SET cleanup_json=?4, cleanup_seq=?5
                 WHERE task_id=?1 AND attempt_id=?2 AND node_id=?3
                   AND cleanup_json=?6 AND cleanup_seq IS NULL",
                rusqlite::params![
                    task.as_str(),
                    attempt.as_str(),
                    node.as_str(),
                    cleanup_json,
                    seq,
                    persisted
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    async fn node_terminal_evidence_v3(
        &self,
        task: &TaskId,
        attempt: &AttemptId,
    ) -> Result<Vec<bridge_core::task_store::NodeTerminalEvidenceV3>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut statement = conn
            .prepare(
                "SELECT node_id, primary_json, cleanup_json, resource_flight_id,
                        primary_seq, cleanup_seq
                 FROM task_node_terminals_v3
                 WHERE task_id=?1 AND attempt_id=?2 ORDER BY node_id",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let rows = statement
            .query_map(rusqlite::params![task.as_str(), attempt.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                ))
            })
            .map_err(|_| BridgeError::StoreFailure)?;
        let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
        let mut evidence = Vec::new();
        let mut saw_reserved_row = false;
        for row in rows {
            let (node, primary_json, cleanup_json, resource_flight_id, primary_seq, cleanup_seq) =
                row.map_err(|_| BridgeError::StoreFailure)?;
            saw_reserved_row = true;
            let node = NodeId::parse(node).map_err(|_| BridgeError::StoreFailure)?;
            let resource_flight_id =
                bridge_core::resource_flight::ResourceFlightIdV1::parse(&resource_flight_id)
                    .map_err(|_| BridgeError::StoreFailure)?;
            let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
                cleanup_json.as_bytes(),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
            cleanup
                .validate_for_attempt(attempt, &resource_flight_id)
                .map_err(|_| BridgeError::StoreFailure)?;
            if primary_json == placeholder {
                if primary_seq.is_some() || cleanup_seq.is_some() {
                    return Err(BridgeError::StoreFailure);
                }
                continue;
            }
            bridge_core::execution_policy::NodePrimaryRecordV3::decode_canonical(
                primary_json.as_bytes(),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
            if primary_seq.is_none() {
                return Err(BridgeError::StoreFailure);
            }
            evidence.push(bridge_core::task_store::NodeTerminalEvidenceV3 {
                node,
                primary_json,
                cleanup_json,
            });
        }
        if saw_reserved_row {
            Ok(evidence)
        } else {
            Err(BridgeError::StoreFailure)
        }
    }

    async fn workflow_task_evidence(
        &self,
        task: &TaskId,
    ) -> Result<bridge_core::task_store::WorkflowTaskEvidenceV1, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let row: Option<(Option<String>, Option<String>, i64)> = conn
            .query_row(
                "SELECT workflow_outcome, policy_trigger_json, terminal_projection_ready
                 FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let (outcome, policy_trigger_json, terminal_projection_ready) =
            row.ok_or(BridgeError::StoreFailure)?;
        let workflow_outcome = match terminal_projection_ready {
            0 => None,
            1 => outcome
                .as_deref()
                .map(parse_workflow_durable_outcome)
                .transpose()?,
            _ => return Err(BridgeError::StoreFailure),
        };
        Ok(bridge_core::task_store::WorkflowTaskEvidenceV1 {
            workflow_outcome,
            policy_trigger_json,
        })
    }

    async fn set_terminal_sequenced(
        &self,
        task: &TaskId,
        operation_id: &OperationId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
    ) -> Result<i64, BridgeError> {
        self.set_terminal_sequenced_inner(task, operation_id, status, result, error, ts, None)
    }
    async fn set_recovery_terminal(
        &self,
        observed: &bridge_core::task_store::TaskRecord,
        operation_id: &OperationId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
    ) -> Result<i64, BridgeError> {
        if observed.status != bridge_core::task_store::TaskRecordStatus::Working {
            return Err(BridgeError::StoreFailure);
        }
        self.set_terminal_sequenced_inner(
            &observed.id,
            operation_id,
            status,
            result,
            error,
            ts,
            Some(observed.resume_attempts),
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn set_terminal_sequenced_pending(
        &self,
        task: &TaskId,
        operation_id: &OperationId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
        attempt_id: &bridge_core::ids::AttemptId,
        terminal: &bridge_core::workflow_history::AttemptTerminal,
    ) -> Result<i64, BridgeError> {
        if !status.is_terminal() || terminal.validate().is_err() {
            return Err(BridgeError::StoreFailure);
        }
        let workflow_outcome =
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::parse_closed(
                &terminal.outcome,
            )
            .ok_or(BridgeError::StoreFailure)?;
        let expected_status = match workflow_outcome {
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Completed
            | bridge_core::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded => {
                bridge_core::task_store::TaskRecordStatus::Completed
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Failed => {
                bridge_core::task_store::TaskRecordStatus::Failed
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Canceled => {
                bridge_core::task_store::TaskRecordStatus::Canceled
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Interrupted => {
                bridge_core::task_store::TaskRecordStatus::Interrupted
            }
        };
        if status != expected_status {
            return Err(BridgeError::StoreFailure);
        }
        let terminal_json =
            serde_json::to_string(terminal).map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        let current: Option<(
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        )> = tx
            .query_row(
                "SELECT t.status, t.result, t.error, t.terminal_seq,
                        t.terminal_projection_ready, t.terminal_projection_attempt_id,
                        t.terminal_projection_json, t.workflow_outcome, l.locator_json
                 FROM tasks t
                 JOIN task_attempt_locators l ON l.task_id=t.id
                 WHERE t.id=?1",
                rusqlite::params![task.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let (
            current_status,
            current_result,
            current_error,
            current_terminal_seq,
            ready,
            pending_attempt,
            pending_json,
            current_workflow_outcome,
            locator_json,
        ) = current.ok_or(BridgeError::StoreFailure)?;
        if !matches!(ready, 0 | 1) {
            return Err(BridgeError::StoreFailure);
        }
        let locator: bridge_core::task_store::TaskAttemptLocator =
            serde_json::from_str(&locator_json).map_err(|_| BridgeError::StoreFailure)?;
        if !locator.belongs_to(task) || locator.identity.attempt_id != *attempt_id {
            return Err(BridgeError::StoreFailure);
        }
        if ready == 0 {
            let prior: bridge_core::workflow_history::AttemptTerminal =
                serde_json::from_str(pending_json.as_deref().ok_or(BridgeError::StoreFailure)?)
                    .map_err(|_| BridgeError::StoreFailure)?;
            let compatible = current_status == status.as_str()
                && current_result.as_deref() == result
                && current_error.as_deref() == error
                && pending_attempt.as_deref() == Some(attempt_id.as_str())
                && current_workflow_outcome.as_deref() == Some(workflow_outcome.as_str())
                && prior == *terminal;
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return compatible
                .then_some(current_terminal_seq.ok_or(BridgeError::StoreFailure)?)
                .ok_or(BridgeError::StoreFailure);
        }
        if current_status != "working"
            || current_terminal_seq.is_some()
            || pending_attempt.is_some()
            || pending_json.is_some()
            || current_workflow_outcome.is_some()
        {
            return Err(BridgeError::StoreFailure);
        }

        let changed = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq=last_event_seq+2,
                    last_artifact_ms=CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END,
                    status=?3, result=?4, error=?5, updated_ms=?6,
                    terminal_seq=last_event_seq+2,
                    terminal_projection_ready=0,
                    terminal_projection_attempt_id=?7,
                    terminal_projection_json=?8,
                    workflow_outcome=?9
                 WHERE id=?1 AND status='working' AND terminal_projection_ready=1",
                rusqlite::params![
                    task.as_str(),
                    durable_retention_ms((self.now_ms)()),
                    status.as_str(),
                    result,
                    error,
                    durable_retention_ms(ts),
                    attempt_id.as_str(),
                    terminal_json,
                    workflow_outcome.as_str(),
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT terminal_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "DELETE FROM task_node_starts WHERE task_id=?1",
            rusqlite::params![task.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: bridge_core::orch::OrchEventKind::Terminal {
                status: bridge_core::task_store::terminal_status_from_record(&status),
                output: result.or(error).unwrap_or("").to_owned(),
            },
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    #[allow(clippy::too_many_arguments)]
    async fn compare_set_detached_terminal_v3(
        &self,
        task: &TaskId,
        attempt_id: &bridge_core::ids::AttemptId,
        operation_id: &OperationId,
        status: bridge_core::task_store::TaskRecordStatus,
        result: Option<&str>,
        error: Option<&str>,
        ts: i64,
        terminal: &bridge_core::workflow_history::AttemptTerminal,
    ) -> Result<bridge_core::task_store::DetachedTerminalCas, BridgeError> {
        use bridge_core::task_store::DetachedTerminalCas;
        if !status.is_terminal() || terminal.validate().is_err() {
            return Err(BridgeError::StoreFailure);
        }
        let workflow_outcome =
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::parse_closed(
                &terminal.outcome,
            )
            .ok_or(BridgeError::StoreFailure)?;
        let expected_status = match workflow_outcome {
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Completed
            | bridge_core::execution_policy::WorkflowDurableOutcomeV1::CompletedDegraded => {
                bridge_core::task_store::TaskRecordStatus::Completed
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Failed => {
                bridge_core::task_store::TaskRecordStatus::Failed
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Canceled => {
                bridge_core::task_store::TaskRecordStatus::Canceled
            }
            bridge_core::execution_policy::WorkflowDurableOutcomeV1::Interrupted => {
                bridge_core::task_store::TaskRecordStatus::Interrupted
            }
        };
        if status != expected_status {
            return Err(BridgeError::StoreFailure);
        }
        let terminal_json =
            serde_json::to_string(terminal).map_err(|_| BridgeError::StoreFailure)?;
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let tx = immediate_transaction(&conn)?;
        let current: Option<(
            String,
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        )> = tx
            .query_row(
                "SELECT t.status, t.workflow, t.result, t.error, t.terminal_seq,
                        t.terminal_projection_ready, t.terminal_projection_attempt_id,
                        t.terminal_projection_json, t.workflow_outcome, l.locator_json,
                        t.workflow_spec_json, a.workflow_snapshot_json, a.roster_json
                 FROM tasks t
                 JOIN task_attempt_locators l ON l.task_id=t.id
                 LEFT JOIN task_v3_atomic_admissions a
                   ON a.task_id=t.id AND a.attempt_id=?2
                 WHERE t.id=?1",
                rusqlite::params![task.as_str(), attempt_id.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                        row.get(11)?,
                        row.get(12)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;
        let Some((
            current_status,
            current_workflow,
            current_result,
            current_error,
            current_terminal_seq,
            ready,
            pending_attempt,
            pending_json,
            current_workflow_outcome,
            locator_json,
            workflow_spec_json,
            admission_snapshot_json,
            admission_roster_json,
        )) = current
        else {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        };
        if !matches!(ready, 0 | 1) {
            return Err(BridgeError::StoreFailure);
        }
        let locator: bridge_core::task_store::TaskAttemptLocator =
            serde_json::from_str(&locator_json).map_err(|_| BridgeError::StoreFailure)?;
        let Some(admission_snapshot_json) = admission_snapshot_json.as_deref() else {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        };
        let Some(admission_roster_json) = admission_roster_json.as_deref() else {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        };
        let snapshot = match bridge_core::run_spec::WorkflowSnapshotV3::decode(
            admission_snapshot_json.as_bytes(),
        ) {
            Ok(snapshot) => snapshot,
            Err(_) => {
                tx.commit().map_err(|_| BridgeError::StoreFailure)?;
                return Ok(DetachedTerminalCas::Conflict);
            }
        };
        if !locator.belongs_to(task)
            || locator.identity.attempt_id != *attempt_id
            || workflow_spec_json.as_deref() != Some(admission_snapshot_json)
            || snapshot.attempt != locator.identity
            || snapshot.delivery_spec.graph.id.as_str() != current_workflow.as_str()
            || snapshot.predecessor_snapshot_digest.is_some()
            || snapshot.r2f1b.activation
                != bridge_core::execution_policy::DeadlineActivationV2::AutomaticR2f1b
        {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        }
        let rows = tx
            .prepare(
                "SELECT node_id, primary_json, cleanup_json, resource_flight_id,
                        primary_seq, cleanup_seq
                 FROM task_node_terminals_v3
                 WHERE task_id=?1 AND attempt_id=?2 ORDER BY node_id",
            )
            .map_err(|_| BridgeError::StoreFailure)?
            .query_map(
                rusqlite::params![task.as_str(), attempt_id.as_str()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                    ))
                },
            )
            .map_err(|_| BridgeError::StoreFailure)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| BridgeError::StoreFailure)?;
        if rows.is_empty() {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        }
        let roster_json = serde_json::to_string(
            &rows
                .iter()
                .map(|(node, _, _, flight, _, _)| (node.clone(), flight.clone()))
                .collect::<Vec<_>>(),
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        if admission_roster_json != roster_json.as_str() {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        }
        let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
        for (_node, primary_json, cleanup_json, resource_flight_id, primary_seq, cleanup_seq) in
            &rows
        {
            let resource_flight_id =
                bridge_core::resource_flight::ResourceFlightIdV1::parse(resource_flight_id)
                    .map_err(|_| BridgeError::StoreFailure)?;
            let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
                cleanup_json.as_bytes(),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
            cleanup
                .validate_for_attempt(attempt_id, &resource_flight_id)
                .map_err(|_| BridgeError::StoreFailure)?;
            if primary_json == &placeholder {
                if primary_seq.is_some() || cleanup_seq.is_some() {
                    tx.commit().map_err(|_| BridgeError::StoreFailure)?;
                    return Ok(DetachedTerminalCas::Conflict);
                }
            } else {
                bridge_core::execution_policy::NodePrimaryRecordV3::decode_canonical(
                    primary_json.as_bytes(),
                )
                .map_err(|_| BridgeError::StoreFailure)?;
                if primary_seq.is_none() {
                    tx.commit().map_err(|_| BridgeError::StoreFailure)?;
                    return Ok(DetachedTerminalCas::Conflict);
                }
            }
        }
        if ready == 0 || current_status != "working" {
            let compatible = current_status == status.as_str()
                && current_result.as_deref() == result
                && current_error.as_deref() == error
                && pending_attempt.as_deref() == Some(attempt_id.as_str())
                && pending_json.as_deref() == Some(terminal_json.as_str())
                && current_workflow_outcome.as_deref() == Some(workflow_outcome.as_str());
            let seq = current_terminal_seq.ok_or(BridgeError::StoreFailure)?;
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(if compatible {
                DetachedTerminalCas::Replayed { seq }
            } else {
                DetachedTerminalCas::Conflict
            });
        }
        if current_terminal_seq.is_some()
            || pending_attempt.is_some()
            || pending_json.is_some()
            || current_workflow_outcome.is_some()
        {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        }
        let changed = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq=last_event_seq+2,
                    last_artifact_ms=CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END,
                    status=?3, result=?4, error=?5, updated_ms=?6,
                    terminal_seq=last_event_seq+2,
                    terminal_projection_ready=0,
                    terminal_projection_attempt_id=?7,
                    terminal_projection_json=?8,
                    workflow_outcome=?9
                 WHERE id=?1 AND status='working' AND terminal_projection_ready=1",
                rusqlite::params![
                    task.as_str(),
                    durable_retention_ms((self.now_ms)()),
                    status.as_str(),
                    result,
                    error,
                    durable_retention_ms(ts),
                    attempt_id.as_str(),
                    terminal_json,
                    workflow_outcome.as_str(),
                ],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(DetachedTerminalCas::Conflict);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT terminal_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        tx.execute(
            "DELETE FROM task_node_starts WHERE task_id=?1",
            rusqlite::params![task.as_str()],
        )
        .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: operation_id.clone(),
            session: None,
            source: None,
            kind: bridge_core::orch::OrchEventKind::Terminal {
                status: bridge_core::task_store::terminal_status_from_record(&status),
                output: result.or(error).unwrap_or("").to_owned(),
            },
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(DetachedTerminalCas::Applied { seq })
    }

    async fn pending_terminal_projection(
        &self,
        task: &TaskId,
    ) -> Result<Option<bridge_core::task_store::PendingTerminalProjection>, BridgeError> {
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        conn.query_row(
            "SELECT id, workflow, status, result, error, created_ms, updated_ms,
                    last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                    batch_id, item_id, artifacts_purged_at, terminal_seq,
                    terminal_projection_attempt_id, terminal_projection_json
             FROM tasks WHERE id=?1 AND terminal_projection_ready=0",
            rusqlite::params![task.as_str()],
            row_to_pending_terminal_projection,
        )
        .optional()
        .map_err(|_| BridgeError::StoreFailure)?
        .transpose()
    }

    async fn pending_terminal_projections(
        &self,
    ) -> Result<Vec<bridge_core::task_store::PendingTerminalProjection>, BridgeError> {
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let mut statement = conn
            .prepare(
                "SELECT id, workflow, status, result, error, created_ms, updated_ms,
                        last_artifact_ms, input, workflow_spec_json, resume_attempts, session_cwd,
                        batch_id, item_id, artifacts_purged_at, terminal_seq,
                        terminal_projection_attempt_id, terminal_projection_json
                 FROM tasks WHERE terminal_projection_ready=0 ORDER BY id",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let rows = statement
            .query_map([], row_to_pending_terminal_projection)
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut pending = Vec::new();
        for row in rows {
            pending.push(row.map_err(|_| BridgeError::StoreFailure)??);
        }
        Ok(pending)
    }

    async fn mark_terminal_projection_ready(
        &self,
        task: &TaskId,
        attempt_id: &bridge_core::ids::AttemptId,
    ) -> Result<(), BridgeError> {
        let conn = self.conn.lock().map_err(|_| BridgeError::StoreFailure)?;
        let changed = conn
            .execute(
                "UPDATE tasks SET terminal_projection_ready=1
                 WHERE id=?1 AND terminal_projection_ready=0
                   AND terminal_projection_attempt_id=?2",
                rusqlite::params![task.as_str(), attempt_id.as_str()],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if changed != 1 {
            return Err(BridgeError::StoreFailure);
        }
        Ok(())
    }

    async fn record_event_sequenced(
        &self,
        task: &TaskId,
        op: &OperationId,
        ts: i64,
        kind: bridge_core::orch::OrchEventKind,
    ) -> Result<i64, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let n = tx
            .execute(
                "UPDATE tasks SET
                    last_event_seq = last_event_seq + 1,
                    last_artifact_ms = CASE
                        WHEN last_artifact_ms IS NULL OR last_artifact_ms < ?2 THEN ?2
                        ELSE last_artifact_ms
                    END
                 WHERE id=?1",
                rusqlite::params![task.as_str(), durable_retention_ms((self.now_ms)())],
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        if n == 0 {
            return Err(BridgeError::StoreFailure);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT last_event_seq FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| row.get(0),
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let event = bridge_core::orch::OrchEvent {
            v: bridge_core::orch::ORCH_V,
            seq,
            ts_ms: ts,
            operation_id: op.clone(),
            session: None,
            source: None,
            kind,
        };
        insert_journal_event(&tx, task, &event)?;
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(seq)
    }

    async fn journal_from(
        &self,
        task: &TaskId,
        after_seq: i64,
    ) -> Result<Vec<bridge_core::orch::OrchEvent>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let pending_terminal_seq = terminal_projection_boundary(&conn, task)?;
        let mut stmt = conn
            .prepare(
                "SELECT seq, event_json FROM task_journal
                 WHERE task_id=?1 AND seq>?2 ORDER BY seq",
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut rows = stmt
            .query(rusqlite::params![task.as_str(), after_seq])
            .map_err(|_| BridgeError::StoreFailure)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
            let seq: i64 = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
            let event_json: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
            if pending_terminal_seq.is_some_and(|terminal| seq >= terminal) {
                continue;
            }
            let mut event: bridge_core::orch::OrchEvent =
                serde_json::from_str(&event_json).map_err(|_| BridgeError::StoreFailure)?;
            event.seq = seq;
            out.push(event);
        }
        Ok(out)
    }

    async fn journal_fold_inputs(
        &self,
        task: &TaskId,
    ) -> Result<bridge_core::task_store::JournalFoldInputs, BridgeError> {
        use bridge_core::task_store::{JournalFoldInputs, JournalScalars, TaskRecordStatus};
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let (
            mut status_s,
            mut result,
            mut error,
            mut terminal_seq,
            mut cut_seq,
            complete_from_birth,
            terminal_projection_ready,
        ): (
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            i64,
            i64,
            i64,
        ) = tx
            .query_row(
                "SELECT status, result, error, terminal_seq, last_event_seq,
                        journal_complete_from_birth, terminal_projection_ready
                 FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        let pending_terminal_seq = match terminal_projection_ready {
            1 => None,
            0 => {
                let seq = terminal_seq.ok_or(BridgeError::StoreFailure)?;
                status_s = TaskRecordStatus::Working.as_str().to_owned();
                result = None;
                error = None;
                terminal_seq = None;
                cut_seq = seq.saturating_sub(1);
                Some(seq)
            }
            _ => return Err(BridgeError::StoreFailure),
        };

        let scalars = JournalScalars {
            status: TaskRecordStatus::parse(&status_s).ok_or(BridgeError::StoreFailure)?,
            result,
            error,
            terminal_seq,
            cut_seq,
        };
        let events = {
            let mut stmt = tx
                .prepare(
                    "SELECT seq, event_json FROM task_journal
                     WHERE task_id=?1 ORDER BY seq",
                )
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut rows = stmt
                .query(rusqlite::params![task.as_str()])
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut out = Vec::new();
            while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
                let seq: i64 = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
                let event_json: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
                if pending_terminal_seq.is_some_and(|terminal| seq >= terminal) {
                    continue;
                }
                let mut event: bridge_core::orch::OrchEvent =
                    serde_json::from_str(&event_json).map_err(|_| BridgeError::StoreFailure)?;
                event.seq = seq;
                out.push(event);
            }
            out
        };
        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(JournalFoldInputs {
            complete_from_birth: complete_from_birth != 0,
            scalars,
            events,
        })
    }

    async fn journal_jsonl_bounded(
        &self,
        task: &TaskId,
        max_events: usize,
        max_bytes: usize,
    ) -> Result<bridge_core::task_store::JournalRead, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)?;
        let pending_terminal_seq = terminal_projection_boundary(&tx, task)?;

        let (events, bytes): (i64, i64) = tx
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(length(CAST(event_json AS BLOB))+1),0)
                 FROM task_journal WHERE task_id=?1 AND (?2 IS NULL OR seq < ?2)",
                rusqlite::params![task.as_str(), pending_terminal_seq],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|_| BridgeError::StoreFailure)?;

        if events as usize > max_events || bytes as usize > max_bytes {
            tx.commit().map_err(|_| BridgeError::StoreFailure)?;
            return Ok(bridge_core::task_store::JournalRead::TooLarge {
                events: events as u64,
                bytes: bytes as u64,
            });
        }

        let jsonl = {
            let mut stmt = tx
                .prepare(
                    "SELECT seq, event_json FROM task_journal
                 WHERE task_id=?1 AND (?2 IS NULL OR seq < ?2) ORDER BY seq",
                )
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut rows = stmt
                .query(rusqlite::params![task.as_str(), pending_terminal_seq])
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut out = String::with_capacity(bytes as usize);
            while let Some(row) = rows.next().map_err(|_| BridgeError::StoreFailure)? {
                let event_json: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
                out.push_str(&event_json);
                out.push('\n');
            }
            out
        };

        tx.commit().map_err(|_| BridgeError::StoreFailure)?;
        Ok(bridge_core::task_store::JournalRead::Body {
            jsonl,
            events: events as u64,
            bytes: bytes as u64,
        })
    }

    async fn node_checkpoint_nodes(&self, task: &TaskId) -> Result<Vec<NodeId>, BridgeError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT node_id FROM task_node_checkpoints
                 WHERE task_id=?1 ORDER BY COALESCE(seq, 0), ts, node_id",
            )
            .map_err(|_| BridgeError::StoreFailure)?;

        let nodes = stmt
            .query_map(rusqlite::params![task.as_str()], |row| {
                let raw: String = row.get(0)?;
                NodeId::parse(raw).map_err(|_| rusqlite::Error::InvalidQuery)
            })
            .map_err(|_| BridgeError::StoreFailure)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| BridgeError::StoreFailure)?;

        Ok(nodes)
    }

    async fn node_checkpoint_output(
        &self,
        task: &TaskId,
        node: &NodeId,
        max_bytes: usize,
    ) -> Result<Option<bridge_core::task_store::NodeCheckpointOutput>, BridgeError> {
        // Saturate to i64::MAX: SQLite binds i64, and `max_bytes as i64` would wrap a huge
        // configured cap (usize near/above i64::MAX) to a negative value, making the
        // `<= ?3` gate reject every artifact. `[traces].artifact_max_bytes` only rejects 0.
        let max_bytes_i64 = i64::try_from(max_bytes).unwrap_or(i64::MAX);
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT
                (CASE WHEN length(CAST(output AS BLOB)) <= ?3 THEN output END),
                ok,
                usage_json,
                length(CAST(output AS BLOB))
             FROM task_node_checkpoints
             WHERE task_id=?1 AND node_id=?2",
                rusqlite::params![task.as_str(), node.as_str(), max_bytes_i64],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(|_| BridgeError::StoreFailure)?;

        let Some((output, ok, usage_json, bytes)) = row else {
            return Ok(None);
        };

        if output.is_none() {
            return Ok(Some(
                bridge_core::task_store::NodeCheckpointOutput::TooLarge {
                    bytes: bytes as u64,
                },
            ));
        }

        let usage = usage_json
            .as_deref()
            .map(serde_json::from_str::<bridge_core::orch::UsageSnapshot>)
            .transpose()
            .map_err(|_| BridgeError::StoreFailure)?;

        Ok(Some(bridge_core::task_store::NodeCheckpointOutput::Found {
            output: output.unwrap(),
            ok: ok != 0,
            usage,
            bytes: bytes as u64,
        }))
    }

    async fn progress_snapshot(
        &self,
        task: &TaskId,
    ) -> Result<bridge_core::task_store::TaskProgressSnapshot, BridgeError> {
        use bridge_core::task_store::TaskProgressSnapshot;
        let conn = self.conn.lock().unwrap();
        // Use a transaction for a consistent read so cut_seq is exact.
        let tx = immediate_transaction(&conn)?;
        // Read task row: status, result, error, terminal_seq, last_event_seq.
        let (
            mut status_s,
            mut result,
            mut error,
            mut terminal_seq,
            mut cut_seq,
            terminal_projection_ready,
        ): (
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            i64,
            i64,
        ) = tx
            .query_row(
                "SELECT status, result, error, terminal_seq, last_event_seq,
                        terminal_projection_ready FROM tasks WHERE id=?1",
                rusqlite::params![task.as_str()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .map_err(|_| BridgeError::StoreFailure)?;
        match terminal_projection_ready {
            1 => {}
            0 => {
                let seq = terminal_seq.ok_or(BridgeError::StoreFailure)?;
                status_s = bridge_core::task_store::TaskRecordStatus::Working
                    .as_str()
                    .to_owned();
                result = None;
                error = None;
                terminal_seq = None;
                cut_seq = seq.saturating_sub(1);
            }
            _ => return Err(BridgeError::StoreFailure),
        }
        let status = bridge_core::task_store::TaskRecordStatus::parse(&status_s)
            .ok_or(BridgeError::StoreFailure)?;
        // Read checkpoints ordered by seq (NULL seq → 0 via COALESCE).
        // Each stmt+rows pair is in its own scope so the borrow is released before the next prepare.
        let checkpoints: Vec<(NodeId, String, bool, i64)> = {
            let mut cp_stmt = tx
                .prepare(
                    "SELECT node_id, output, ok, COALESCE(seq, 0) FROM task_node_checkpoints
                     WHERE task_id=?1 ORDER BY COALESCE(seq, 0)",
                )
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut cp_rows = cp_stmt
                .query(rusqlite::params![task.as_str()])
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut out = Vec::new();
            while let Some(row) = cp_rows.next().map_err(|_| BridgeError::StoreFailure)? {
                let node_s: String = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
                let output: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
                let ok_i: i64 = row.get(2).map_err(|_| BridgeError::StoreFailure)?;
                let seq: i64 = row.get(3).map_err(|_| BridgeError::StoreFailure)?;
                let node = NodeId::parse(node_s).map_err(|_| BridgeError::StoreFailure)?;
                out.push((node, output, ok_i != 0, seq));
            }
            out
        };
        // Read in-progress start rows ordered by seq.
        let starts: Vec<(NodeId, i64)> = {
            let mut st_stmt = tx
                .prepare("SELECT node_id, seq FROM task_node_starts WHERE task_id=?1 ORDER BY seq")
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut st_rows = st_stmt
                .query(rusqlite::params![task.as_str()])
                .map_err(|_| BridgeError::StoreFailure)?;
            let mut out = Vec::new();
            while let Some(row) = st_rows.next().map_err(|_| BridgeError::StoreFailure)? {
                let node_s: String = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
                let seq: i64 = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
                let node = NodeId::parse(node_s).map_err(|_| BridgeError::StoreFailure)?;
                out.push((node, seq));
            }
            out
        };
        // Read-only transaction: commit or just let it drop — either is fine.
        drop(tx);
        Ok(TaskProgressSnapshot {
            status,
            result,
            error,
            checkpoints,
            starts,
            terminal_seq,
            cut_seq,
        })
    }
}

pub(super) fn terminal_projection_boundary(
    conn: &rusqlite::Connection,
    task: &TaskId,
) -> Result<Option<i64>, BridgeError> {
    let (ready, terminal_seq): (i64, Option<i64>) = conn
        .query_row(
            "SELECT terminal_projection_ready, terminal_seq FROM tasks WHERE id=?1",
            rusqlite::params![task.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|_| BridgeError::StoreFailure)?;
    match ready {
        1 => Ok(None),
        0 => Ok(Some(terminal_seq.ok_or(BridgeError::StoreFailure)?)),
        _ => Err(BridgeError::StoreFailure),
    }
}

pub(super) fn parse_workflow_durable_outcome(
    value: &str,
) -> Result<bridge_core::execution_policy::WorkflowDurableOutcomeV1, BridgeError> {
    use bridge_core::execution_policy::WorkflowDurableOutcomeV1;
    match value {
        "completed" => Ok(WorkflowDurableOutcomeV1::Completed),
        "completed_degraded" => Ok(WorkflowDurableOutcomeV1::CompletedDegraded),
        "failed" => Ok(WorkflowDurableOutcomeV1::Failed),
        "canceled" => Ok(WorkflowDurableOutcomeV1::Canceled),
        "interrupted" => Ok(WorkflowDurableOutcomeV1::Interrupted),
        _ => Err(BridgeError::StoreFailure),
    }
}

pub(super) fn row_to_task(
    row: &rusqlite::Row,
) -> Result<bridge_core::task_store::TaskRecord, BridgeError> {
    use bridge_core::task_store::{TaskRecord, TaskRecordStatus};
    let id: String = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
    let workflow: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
    let status_s: String = row.get(2).map_err(|_| BridgeError::StoreFailure)?;
    let result: Option<String> = row.get(3).map_err(|_| BridgeError::StoreFailure)?;
    let error: Option<String> = row.get(4).map_err(|_| BridgeError::StoreFailure)?;
    let created_ms: i64 = row.get(5).map_err(|_| BridgeError::StoreFailure)?;
    let updated_ms: i64 = row.get(6).map_err(|_| BridgeError::StoreFailure)?;
    let last_artifact_ms: Option<i64> = row.get(7).map_err(|_| BridgeError::StoreFailure)?;
    let input: Option<String> = row.get(8).map_err(|_| BridgeError::StoreFailure)?;
    let workflow_spec_json: Option<String> = row.get(9).map_err(|_| BridgeError::StoreFailure)?;
    let resume_attempts: Option<i64> = row.get(10).map_err(|_| BridgeError::StoreFailure)?;
    let session_cwd: Option<String> = row.get(11).map_err(|_| BridgeError::StoreFailure)?;
    let batch_id: Option<String> = row.get(12).map_err(|_| BridgeError::StoreFailure)?;
    let item_id: Option<String> = row.get(13).map_err(|_| BridgeError::StoreFailure)?;
    let artifacts_purged_at: Option<i64> = row.get(14).map_err(|_| BridgeError::StoreFailure)?;
    Ok(TaskRecord {
        id: TaskId::parse(id).map_err(|_| BridgeError::StoreFailure)?,
        workflow,
        status: TaskRecordStatus::parse(&status_s).ok_or(BridgeError::StoreFailure)?,
        result,
        error,
        created_ms,
        updated_ms,
        last_artifact_ms,
        input: input.unwrap_or_default(),
        workflow_spec_json,
        resume_attempts: resume_attempts.unwrap_or(0) as u32,
        session_cwd,
        batch_id: batch_id
            .map(bridge_core::ids::BatchId::parse)
            .transpose()
            .map_err(|_| BridgeError::StoreFailure)?,
        item_id,
        artifacts_purged_at,
    })
}

pub(super) fn project_task_record(
    mut task: bridge_core::task_store::TaskRecord,
    terminal_projection_ready: i64,
) -> Result<bridge_core::task_store::TaskRecord, BridgeError> {
    match terminal_projection_ready {
        1 => Ok(task),
        0 => {
            task.status = bridge_core::task_store::TaskRecordStatus::Working;
            task.result = None;
            task.error = None;
            Ok(task)
        }
        _ => Err(BridgeError::StoreFailure),
    }
}

pub(super) fn row_to_pending_terminal_projection(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<bridge_core::task_store::PendingTerminalProjection, BridgeError>> {
    Ok((|| {
        let task = row_to_task(row)?;
        if !task.status.is_terminal() {
            return Err(BridgeError::StoreFailure);
        }
        let terminal_seq: Option<i64> = row.get(15).map_err(|_| BridgeError::StoreFailure)?;
        let attempt_id: Option<String> = row.get(16).map_err(|_| BridgeError::StoreFailure)?;
        let terminal_json: Option<String> = row.get(17).map_err(|_| BridgeError::StoreFailure)?;
        let attempt_id =
            bridge_core::ids::AttemptId::parse(attempt_id.ok_or(BridgeError::StoreFailure)?)
                .map_err(|_| BridgeError::StoreFailure)?;
        let terminal: bridge_core::workflow_history::AttemptTerminal =
            serde_json::from_str(terminal_json.as_deref().ok_or(BridgeError::StoreFailure)?)
                .map_err(|_| BridgeError::StoreFailure)?;
        terminal.validate().map_err(|_| BridgeError::StoreFailure)?;
        Ok(bridge_core::task_store::PendingTerminalProjection {
            task,
            attempt_id,
            terminal_seq: terminal_seq.ok_or(BridgeError::StoreFailure)?,
            terminal,
        })
    })())
}

pub(super) fn row_to_batch(
    row: &rusqlite::Row,
) -> Result<bridge_core::task_store::BatchRecord, BridgeError> {
    use bridge_core::task_store::BatchRecord;
    let id: String = row.get(0).map_err(|_| BridgeError::StoreFailure)?;
    let workflow: String = row.get(1).map_err(|_| BridgeError::StoreFailure)?;
    let concurrency: i64 = row.get(2).map_err(|_| BridgeError::StoreFailure)?;
    let total: i64 = row.get(3).map_err(|_| BridgeError::StoreFailure)?;
    let status_s: String = row.get(4).map_err(|_| BridgeError::StoreFailure)?;
    let items_json: String = row.get(5).map_err(|_| BridgeError::StoreFailure)?;
    let error: Option<String> = row.get(6).map_err(|_| BridgeError::StoreFailure)?;
    let created_ms: i64 = row.get(7).map_err(|_| BridgeError::StoreFailure)?;
    let updated_ms: i64 = row.get(8).map_err(|_| BridgeError::StoreFailure)?;
    Ok(BatchRecord {
        id: bridge_core::ids::BatchId::parse(id).map_err(|_| BridgeError::StoreFailure)?,
        workflow,
        concurrency: concurrency as u32,
        total: total as u32,
        status: parse_batch_status(&status_s).ok_or(BridgeError::StoreFailure)?,
        items_json,
        error,
        created_ms,
        updated_ms,
    })
}

pub(super) fn history_allocation_table_exists(
    conn: &rusqlite::Connection,
) -> Result<bool, SchemaMigrationError> {
    let objects = {
        let mut statement = conn.prepare(
            "SELECT type, name FROM sqlite_master
             WHERE type IN ('table','view')
               AND name COLLATE NOCASE='workflow_history_allocation'
             ORDER BY type, name",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    match objects.as_slice() {
        [] => Ok(false),
        [(object_type, name)]
            if object_type == "table" && name == "workflow_history_allocation" =>
        {
            Ok(true)
        }
        _ => Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationSchema,
        )),
    }
}

pub(super) fn sqlite_persisted_value_is_invalid(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::FromSqlConversionFailure(_, _, _)
            | rusqlite::Error::IntegralValueOutOfRange(_, _)
            | rusqlite::Error::InvalidColumnType(_, _, _)
    )
}

pub(super) fn tagged_allocation_row_error(error: rusqlite::Error) -> SchemaMigrationError {
    if sqlite_persisted_value_is_invalid(&error) {
        SchemaMigrationError::Validation(MigrationValidationError::Corruption)
    } else {
        SchemaMigrationError::Sqlite(error)
    }
}

pub(super) const CANONICAL_HISTORY_ALLOCATION_DDL: &str = "
    CREATE TABLE workflow_history_allocation (
        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        allocation_kind TEXT NOT NULL
            CHECK(allocation_kind IN ('configured','platform')),
        allocation_state TEXT NOT NULL
            CHECK(allocation_state IN ('migrating','ready')),
        accounting_version INTEGER NOT NULL CHECK(accounting_version=1),
        byte_limit INTEGER NOT NULL CHECK(byte_limit=134217728),
        slot_limit INTEGER NOT NULL CHECK(slot_limit=100000),
        summary_charge INTEGER NOT NULL CHECK(summary_charge=16384),
        attachment_charge INTEGER NOT NULL CHECK(attachment_charge=1024),
        charged_bytes INTEGER NOT NULL CHECK(charged_bytes>=0 AND charged_bytes<=byte_limit),
        slots_used INTEGER NOT NULL CHECK(slots_used>=0 AND slots_used<=slot_limit),
        terminal_rows INTEGER NOT NULL
            CHECK(terminal_rows>=0 AND terminal_rows<=slots_used),
        CHECK(
            (allocation_kind='configured'
             AND charged_bytes=slots_used*(summary_charge+attachment_charge))
            OR
            (allocation_kind='platform' AND charged_bytes=0
             AND slots_used=0 AND terminal_rows=0)
        )
    )";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum SchemaSqlToken {
    Word(String),
    Number(String),
    Quoted(String),
    Symbol(String),
}

pub(super) fn schema_sql_tokens(sql: &str) -> Option<Vec<SchemaSqlToken>> {
    let mut tokens = Vec::new();
    let mut characters = sql.chars().peekable();
    while let Some(character) = characters.next() {
        if character.is_ascii_whitespace() {
            continue;
        }
        if matches!(character, '\'' | '"') {
            let delimiter = character;
            let mut quoted = String::from(character);
            let mut closed = false;
            while let Some(character) = characters.next() {
                quoted.push(character);
                if character == delimiter {
                    if characters.peek() == Some(&delimiter) {
                        quoted.push(characters.next()?);
                    } else {
                        closed = true;
                        break;
                    }
                }
            }
            if !closed {
                return None;
            }
            tokens.push(SchemaSqlToken::Quoted(quoted));
            continue;
        }
        if character.is_ascii_alphabetic() || character == '_' {
            let mut word = String::from(character.to_ascii_lowercase());
            while let Some(next) = characters.peek() {
                if next.is_ascii_alphanumeric() || *next == '_' {
                    word.push(characters.next()?.to_ascii_lowercase());
                } else {
                    break;
                }
            }
            tokens.push(SchemaSqlToken::Word(word));
            continue;
        }
        if character.is_ascii_digit() {
            let mut number = String::from(character);
            while characters.peek().is_some_and(char::is_ascii_digit) {
                number.push(characters.next()?);
            }
            tokens.push(SchemaSqlToken::Number(number));
            continue;
        }

        let symbol = match character {
            '-' if characters.peek() == Some(&'-') => return None,
            '/' if characters.peek() == Some(&'*') => return None,
            '<' if characters.peek() == Some(&'=') || characters.peek() == Some(&'>') => {
                format!("{character}{}", characters.next()?)
            }
            '>' if characters.peek() == Some(&'=') => {
                format!("{character}{}", characters.next()?)
            }
            '!' if characters.peek() == Some(&'=') => {
                format!("{character}{}", characters.next()?)
            }
            '!' => return None,
            '=' if characters.peek() == Some(&'=') => {
                format!("{character}{}", characters.next()?)
            }
            '|' if characters.peek() == Some(&'|') => {
                format!("{character}{}", characters.next()?)
            }
            '|' => return None,
            '-' if characters.peek() == Some(&'>') => {
                let mut operator = format!("{character}{}", characters.next()?);
                if characters.peek() == Some(&'>') {
                    operator.push(characters.next()?);
                }
                operator
            }
            '(' | ')' | ',' | '.' | ';' | '=' | '<' | '>' | '+' | '-' | '*' | '/' | '%' => {
                String::from(character)
            }
            _ => return None,
        };
        tokens.push(SchemaSqlToken::Symbol(symbol));
    }
    Some(tokens)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TableSqlFingerprint {
    pub(super) clauses: Vec<Vec<SchemaSqlToken>>,
    pub(super) suffix: Vec<SchemaSqlToken>,
}

pub(super) fn table_sql_fingerprint(sql: &str) -> Option<TableSqlFingerprint> {
    let tokens = schema_sql_tokens(sql)?;
    let open = tokens
        .iter()
        .position(|token| token == &SchemaSqlToken::Symbol("(".into()))?;
    let mut clauses = Vec::new();
    let mut clause = Vec::new();
    let mut nested = 0usize;
    let mut close = None;
    for (offset, token) in tokens.iter().enumerate().skip(open + 1) {
        match token {
            SchemaSqlToken::Symbol(symbol) if symbol == "(" => {
                nested = nested.checked_add(1)?;
                clause.push(token.clone());
            }
            SchemaSqlToken::Symbol(symbol) if symbol == ")" => {
                if nested == 0 {
                    if !clause.is_empty() {
                        clauses.push(std::mem::take(&mut clause));
                    }
                    close = Some(offset);
                    break;
                }
                nested -= 1;
                clause.push(token.clone());
            }
            SchemaSqlToken::Symbol(symbol) if symbol == "," && nested == 0 => {
                if clause.is_empty() {
                    return None;
                }
                clauses.push(std::mem::take(&mut clause));
            }
            _ => clause.push(token.clone()),
        }
    }
    let close = close?;
    let suffix = tokens[(close + 1)..]
        .iter()
        .filter(|token| token != &&SchemaSqlToken::Symbol(";".into()))
        .cloned()
        .collect();
    Some(TableSqlFingerprint { clauses, suffix })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SchemaObjectSqlFingerprint {
    Table(Option<TableSqlFingerprint>),
    Other(Option<Vec<SchemaSqlToken>>),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SchemaObjectFingerprint {
    pub(super) object_type: String,
    pub(super) name: String,
    pub(super) table: String,
    pub(super) sql: SchemaObjectSqlFingerprint,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct TableColumnFingerprint {
    pub(super) cid: i64,
    pub(super) name: String,
    pub(super) declared_type: String,
    pub(super) not_null: i64,
    pub(super) default_value: Option<String>,
    pub(super) primary_key_ordinal: i64,
    pub(super) hidden: i64,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ForeignKeyFingerprint {
    pub(super) id: i64,
    pub(super) sequence: i64,
    pub(super) parent_table: String,
    pub(super) from_column: String,
    pub(super) to_column: Option<String>,
    pub(super) on_update: String,
    pub(super) on_delete: String,
    pub(super) match_kind: String,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum IndexColumnReference {
    RowId,
    Expression,
    Column(String),
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct IndexColumnFingerprint {
    pub(super) sequence: i64,
    pub(super) reference: IndexColumnReference,
    pub(super) descending: i64,
    pub(super) collation: String,
    pub(super) key: i64,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct IndexFingerprint {
    pub(super) name: String,
    pub(super) unique: i64,
    pub(super) origin: String,
    pub(super) partial: i64,
    pub(super) columns: Vec<IndexColumnFingerprint>,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct TableFingerprint {
    pub(super) name: String,
    pub(super) columns: Vec<TableColumnFingerprint>,
    pub(super) foreign_keys: Vec<ForeignKeyFingerprint>,
    pub(super) indexes: Vec<IndexFingerprint>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct SqliteSchemaFingerprint {
    pub(super) objects: Vec<SchemaObjectFingerprint>,
    pub(super) tables: Vec<TableFingerprint>,
}

pub(super) fn quote_schema_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

pub(super) fn sqlite_schema_fingerprint(
    conn: &rusqlite::Connection,
) -> Result<SqliteSchemaFingerprint, SchemaMigrationError> {
    let objects = {
        let mut statement = conn.prepare(
            "SELECT type, name, tbl_name, sql
             FROM sqlite_master
             WHERE name NOT GLOB 'sqlite_*'
             ORDER BY type COLLATE BINARY, name COLLATE BINARY",
        )?;
        let rows = statement.query_map([], |row| {
            let object_type = row.get::<_, String>(0)?;
            let sql = row.get::<_, Option<String>>(3)?;
            let sql = if object_type == "table" {
                SchemaObjectSqlFingerprint::Table(sql.as_deref().and_then(table_sql_fingerprint))
            } else {
                SchemaObjectSqlFingerprint::Other(sql.as_deref().and_then(schema_sql_tokens))
            };
            Ok(SchemaObjectFingerprint {
                object_type,
                name: row.get(1)?,
                table: row.get(2)?,
                sql,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let table_names = objects
        .iter()
        .filter(|object| object.object_type == "table")
        .map(|object| object.name.clone())
        .collect::<Vec<_>>();
    let mut tables = Vec::with_capacity(table_names.len());
    for name in table_names {
        let quoted_table = quote_schema_identifier(&name);
        let mut columns = {
            let mut statement = conn.prepare(&format!("PRAGMA table_xinfo({quoted_table})"))?;
            let rows = statement.query_map([], |row| {
                Ok(TableColumnFingerprint {
                    cid: row.get(0)?,
                    name: row.get(1)?,
                    declared_type: row.get(2)?,
                    not_null: row.get(3)?,
                    default_value: row.get(4)?,
                    primary_key_ordinal: row.get(5)?,
                    hidden: row.get(6)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        columns.sort_by_key(|column| column.cid);
        let mut foreign_keys = {
            let mut statement =
                conn.prepare(&format!("PRAGMA foreign_key_list({quoted_table})"))?;
            let rows = statement.query_map([], |row| {
                Ok(ForeignKeyFingerprint {
                    id: row.get(0)?,
                    sequence: row.get(1)?,
                    parent_table: row.get(2)?,
                    from_column: row.get(3)?,
                    to_column: row.get(4)?,
                    on_update: row.get(5)?,
                    on_delete: row.get(6)?,
                    match_kind: row.get(7)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        foreign_keys.sort();
        let mut indexes = {
            let mut statement = conn.prepare(&format!("PRAGMA index_list({quoted_table})"))?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        let mut index_fingerprints = Vec::with_capacity(indexes.len());
        for (index_name, unique, origin, partial) in indexes.drain(..) {
            let quoted_index = quote_schema_identifier(&index_name);
            let columns = {
                let mut statement = conn.prepare(&format!("PRAGMA index_xinfo({quoted_index})"))?;
                let rows = statement.query_map([], |row| {
                    let column_id = row.get::<_, i64>(1)?;
                    let column_name = row.get::<_, Option<String>>(2)?;
                    let reference = match column_id {
                        -1 => IndexColumnReference::RowId,
                        -2 => IndexColumnReference::Expression,
                        _ => IndexColumnReference::Column(
                            column_name.ok_or(rusqlite::Error::InvalidQuery)?,
                        ),
                    };
                    Ok(IndexColumnFingerprint {
                        sequence: row.get(0)?,
                        reference,
                        descending: row.get(3)?,
                        collation: row.get(4)?,
                        key: row.get(5)?,
                    })
                })?;
                rows.collect::<Result<Vec<_>, _>>()?
            };
            index_fingerprints.push(IndexFingerprint {
                name: index_name,
                unique,
                origin,
                partial,
                columns,
            });
        }
        index_fingerprints.sort();
        tables.push(TableFingerprint {
            name,
            columns,
            foreign_keys,
            indexes: index_fingerprints,
        });
    }
    tables.sort();
    Ok(SqliteSchemaFingerprint { objects, tables })
}

pub(super) const SERVED_V021_PRE_HISTORY_SCHEMA_DDL: &str = "
    CREATE TABLE sessions (
        task_id TEXT PRIMARY KEY,
        session_id TEXT,
        pending_request_id TEXT,
        pending_kind TEXT,
        created_at INTEGER NOT NULL DEFAULT 0,
        peer_task_id TEXT,
        cancel_requested INTEGER NOT NULL DEFAULT 0,
        fanout INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE tasks (
        id TEXT PRIMARY KEY,
        workflow TEXT NOT NULL,
        status TEXT NOT NULL,
        result TEXT,
        error TEXT,
        created_ms INTEGER NOT NULL,
        updated_ms INTEGER NOT NULL,
        last_artifact_ms INTEGER,
        artifacts_purged_at INTEGER,
        input TEXT NOT NULL DEFAULT '',
        workflow_spec_json TEXT,
        resume_attempts INTEGER NOT NULL DEFAULT 0,
        last_resume_ms INTEGER,
        session_cwd TEXT,
        last_event_seq INTEGER NOT NULL DEFAULT 0,
        terminal_seq INTEGER,
        journal_complete_from_birth INTEGER NOT NULL DEFAULT 0,
        batch_id TEXT,
        item_id TEXT
    );
    CREATE INDEX idx_tasks_updated ON tasks(updated_ms);
    CREATE UNIQUE INDEX idx_tasks_batch_item
        ON tasks(batch_id, item_id) WHERE batch_id IS NOT NULL;
    CREATE INDEX idx_tasks_artifact_retention
        ON tasks(status, updated_ms, last_artifact_ms);
    CREATE TABLE task_node_checkpoints (
        task_id TEXT NOT NULL,
        node_id TEXT NOT NULL,
        output TEXT NOT NULL,
        ok INTEGER NOT NULL,
        ts INTEGER NOT NULL,
        usage_json TEXT,
        seq INTEGER,
        PRIMARY KEY (task_id, node_id),
        FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
    );
    CREATE TABLE task_node_starts (
        task_id TEXT NOT NULL,
        node_id TEXT NOT NULL,
        seq INTEGER NOT NULL,
        ts INTEGER NOT NULL,
        PRIMARY KEY (task_id, node_id),
        FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
    );
    CREATE TABLE task_journal (
        task_id TEXT NOT NULL,
        seq INTEGER NOT NULL,
        event_json TEXT NOT NULL,
        PRIMARY KEY (task_id, seq),
        FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
    );
    CREATE TABLE turn_log (
        turn_id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        task_id TEXT,
        workflow TEXT,
        node TEXT,
        attempt INTEGER NOT NULL,
        agent TEXT NOT NULL,
        model TEXT,
        effort TEXT,
        mode TEXT,
        prompt_id TEXT,
        started_ms INTEGER,
        completed_ms INTEGER,
        latency_ms INTEGER,
        ttft_ms INTEGER,
        outcome TEXT,
        failure_class TEXT,
        input_tokens INTEGER,
        output_tokens INTEGER,
        thought_tokens INTEGER,
        cached_read_tokens INTEGER,
        cached_write_tokens INTEGER,
        cost_amount REAL,
        cost_currency TEXT,
        traceparent TEXT,
        usage_finalized_ms INTEGER,
        usage_finalization_kind TEXT NOT NULL DEFAULT 'pending'
    );
    CREATE INDEX idx_turn_log_completed ON turn_log(completed_ms);
    CREATE INDEX idx_turn_log_task ON turn_log(task_id, node);
    CREATE INDEX idx_turn_log_eval ON turn_log(prompt_id, model, effort);
    CREATE INDEX idx_turn_log_retention
        ON turn_log(usage_finalized_ms, completed_ms);
    CREATE TABLE batch (
        id TEXT PRIMARY KEY,
        workflow TEXT NOT NULL,
        concurrency INTEGER NOT NULL,
        total INTEGER NOT NULL,
        status TEXT NOT NULL,
        items_json TEXT NOT NULL,
        error TEXT,
        created_ms INTEGER NOT NULL,
        updated_ms INTEGER NOT NULL
    );
    CREATE TABLE harvest_raw_records_v1 (
        audit_id TEXT PRIMARY KEY NOT NULL,
        task_id TEXT NOT NULL,
        run_id TEXT NOT NULL,
        node_id TEXT NOT NULL,
        attempt_id INTEGER NOT NULL
            CHECK (attempt_id >= 0 AND attempt_id <= 4294967295),
        turn_id TEXT NOT NULL,
        backend_id TEXT NOT NULL,
        producer_id TEXT NOT NULL,
        declared_capability_json TEXT NOT NULL,
        raw_body TEXT NOT NULL,
        raw_len_bytes INTEGER NOT NULL CHECK (raw_len_bytes >= 0),
        raw_body_sha256 BLOB NOT NULL CHECK (length(raw_body_sha256) = 32),
        prefix_attestation_json TEXT NOT NULL,
        provenance_sha256 BLOB NOT NULL CHECK (length(provenance_sha256) = 32),
        created_at_ms INTEGER NOT NULL,
        UNIQUE (run_id, node_id, attempt_id, turn_id)
    );
    CREATE TABLE harvest_sanitization_decisions_v1 (
        audit_id TEXT PRIMARY KEY NOT NULL,
        mode TEXT NOT NULL CHECK (mode IN ('off', 'attested_prefix_v1')),
        decision TEXT NOT NULL CHECK (decision IN (
            'kept_off',
            'kept_no_attestation',
            'kept_invalid_attestation',
            'kept_suspicious_attestation',
            'kept_zero_prefix',
            'cut_attested'
        )),
        reason TEXT,
        node_id TEXT NOT NULL,
        producer_id TEXT NOT NULL,
        issuer_id TEXT,
        raw_body_sha256 BLOB NOT NULL CHECK (length(raw_body_sha256) = 32),
        effective_body_sha256 BLOB NOT NULL CHECK (length(effective_body_sha256) = 32),
        raw_len_bytes INTEGER NOT NULL CHECK (raw_len_bytes >= 0),
        effective_len_bytes INTEGER NOT NULL CHECK (effective_len_bytes >= 0),
        cut_byte_offset INTEGER CHECK (cut_byte_offset >= 0),
        provenance_sha256 BLOB NOT NULL CHECK (length(provenance_sha256) = 32),
        suspicious_threshold_percent INTEGER NOT NULL
            CHECK (suspicious_threshold_percent = 90),
        created_at_ms INTEGER NOT NULL,
        FOREIGN KEY (audit_id) REFERENCES harvest_raw_records_v1(audit_id)
            ON DELETE CASCADE
    );
    CREATE INDEX harvest_raw_records_v1_task_idx
        ON harvest_raw_records_v1(task_id, created_at_ms, audit_id);
    CREATE INDEX harvest_raw_records_v1_attempt_idx
        ON harvest_raw_records_v1(run_id, node_id, attempt_id, turn_id);
";
