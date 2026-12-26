use super::*;

pub(super) fn history_error(error: &rusqlite::Error) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    if let rusqlite::Error::SqliteFailure(sqlite, _) = error {
        let reason = match sqlite.code {
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked => R::Locked,
            rusqlite::ErrorCode::ReadOnly => R::ReadOnlyDatabase,
            rusqlite::ErrorCode::PermissionDenied
            | rusqlite::ErrorCode::AuthorizationForStatementDenied => R::Permission,
            rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase => {
                R::Corruption
            }
            rusqlite::ErrorCode::CannotOpen => R::Open,
            rusqlite::ErrorCode::SchemaChanged => R::Migration,
            rusqlite::ErrorCode::FileLockingProtocolFailed
            | rusqlite::ErrorCode::NoLargeFileSupport => R::AdvisoryLockUnsupported,
            rusqlite::ErrorCode::SystemIoFailure => R::Io,
            rusqlite::ErrorCode::DiskFull => R::Io,
            _ => R::Io,
        };
        let extended = sqlite.extended_code;
        return LedgerError::with_sqlite_codes(reason, extended & 0xff, extended);
    }
    let message = error.to_string().to_ascii_lowercase();
    let reason = if message.contains("locked") || message.contains("busy") {
        R::Locked
    } else if message.contains("permission") {
        R::Permission
    } else if message.contains("read-only") || message.contains("readonly") {
        R::ReadOnlyDatabase
    } else if message.contains("corrupt") || message.contains("not a database") {
        R::Corruption
    } else if message.contains("schema") || message.contains("no such table") {
        R::Migration
    } else {
        R::Io
    };
    LedgerError::new(reason)
}

pub(super) fn history_migration_error(
    error: &rusqlite::Error,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let mapped = history_error(error);
    // Only SQL/schema failures become migration failures. Preserve CANTOPEN,
    // IOERR (including extended variants), read-only, lock, capacity, and
    // corruption classifications together with their exact SQLite codes.
    if let rusqlite::Error::SqliteFailure(sqlite, _)
    | rusqlite::Error::SqlInputError { error: sqlite, .. } = error
    {
        if matches!(
            sqlite.code,
            rusqlite::ErrorCode::Unknown
                | rusqlite::ErrorCode::SchemaChanged
                | rusqlite::ErrorCode::ConstraintViolation
                | rusqlite::ErrorCode::TypeMismatch
        ) {
            return LedgerError::with_sqlite_codes(
                R::Migration,
                sqlite.extended_code & 0xff,
                sqlite.extended_code,
            );
        }
    }
    mapped
}

pub(super) fn history_attempt_read_error(
    error: &rusqlite::Error,
) -> bridge_core::workflow_history::LedgerError {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    // The statement itself is schema-sensitive, while a value that cannot be
    // decoded into the declared projection is persisted-row corruption.
    let message = error.to_string().to_ascii_lowercase();
    if message.contains("invalid column type")
        || message.contains("conversion error")
        || message.contains("out of range")
        || message.contains("utf-8")
    {
        LedgerError::new(R::Corruption)
    } else {
        history_migration_error(error)
    }
}

pub(super) fn schema_migration_error(
    error: &SchemaMigrationError,
) -> bridge_core::workflow_history::LedgerError {
    match error {
        SchemaMigrationError::Sqlite(error) => history_migration_error(error),
        SchemaMigrationError::Validation(
            MigrationValidationError::MalformedLocator
            | MigrationValidationError::ConflictingAuthority
            | MigrationValidationError::AllocationKind
            | MigrationValidationError::AllocationSchema,
        ) => bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Migration,
        ),
        SchemaMigrationError::Validation(MigrationValidationError::CapacityProtected) => {
            bridge_core::workflow_history::LedgerError::new(
                bridge_core::workflow_history::LedgerUnavailableReason::CapacityProtected,
            )
        }
        SchemaMigrationError::Validation(MigrationValidationError::UnsupportedConfiguration) => {
            bridge_core::workflow_history::LedgerError::new(
                bridge_core::workflow_history::LedgerUnavailableReason::UnsupportedConfiguration,
            )
        }
        SchemaMigrationError::Validation(MigrationValidationError::Corruption) => {
            bridge_core::workflow_history::LedgerError::new(
                bridge_core::workflow_history::LedgerUnavailableReason::Corruption,
            )
        }
    }
}

pub(super) fn settle_served_attempt_unavailable(
    conn: &rusqlite::Connection,
    task: &TaskId,
    attempt: &bridge_core::ids::AttemptId,
    reason: bridge_core::workflow_history::LedgerUnavailableReason,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let prior: Option<String> = conn
        .query_row(
            "SELECT locator_json FROM task_attempt_locators WHERE task_id=?1",
            rusqlite::params![task.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| history_error(&error))?;
    let mut locator: bridge_core::task_store::TaskAttemptLocator =
        serde_json::from_str(&prior.ok_or_else(|| LedgerError::new(R::Corruption))?)
            .map_err(|_| LedgerError::new(R::Corruption))?;
    if &locator.identity.attempt_id != attempt {
        return Err(LedgerError::new(R::Corruption));
    }
    locator.telemetry_unavailable = Some(reason);
    let json = serde_json::to_string(&locator).map_err(|_| LedgerError::new(R::Schema))?;
    let identity_changed = conn
        .execute(
            "UPDATE attempt_identities
             SET history_disposition=CASE WHEN history_disposition=0 THEN 2
                                          ELSE history_disposition END,
                 history_unavailable_reason=CASE WHEN history_disposition=0 THEN ?3
                                                 ELSE history_unavailable_reason END
             WHERE attempt_id=?1 AND task_id=?2 AND owner_surface='served_task'
               AND (history_disposition IN (0, 1)
                    OR (history_disposition=2 AND history_unavailable_reason=?3))",
            rusqlite::params![attempt.as_str(), task.as_str(), reason.as_str()],
        )
        .map_err(|error| history_error(&error))?;
    if identity_changed != 1 {
        return Err(LedgerError::new(R::Corruption));
    }
    let locator_changed = conn
        .execute(
            "UPDATE task_attempt_locators SET locator_json=?2 WHERE task_id=?1",
            rusqlite::params![task.as_str(), json],
        )
        .map_err(|error| history_error(&error))?;
    if locator_changed != 1 {
        return Err(LedgerError::new(R::Corruption));
    }
    Ok(())
}

pub(super) fn commit_served_reservation_refusal<T>(
    tx: rusqlite::Transaction<'_>,
    row: &bridge_core::workflow_history::AttemptReservation,
    reason: bridge_core::workflow_history::LedgerUnavailableReason,
) -> Result<T, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let task = row
        .task_id
        .as_ref()
        .ok_or_else(|| LedgerError::new(R::Schema))?;
    settle_served_attempt_unavailable(&tx, task, &row.identity.attempt_id, reason)?;
    tx.commit().map_err(|error| history_error(&error))?;
    Err(LedgerError::new(reason))
}

pub(super) struct PersistedReservationProjection<'a> {
    pub(super) attempt_id: &'a str,
    pub(super) execution_id: &'a str,
    pub(super) parent_attempt_id: Option<&'a str>,
    pub(super) ordinal: i64,
    pub(super) task_id: Option<&'a str>,
    pub(super) workflow: &'a str,
    pub(super) task_class: &'a str,
    pub(super) surface: &'a str,
    pub(super) policy: &'a str,
    pub(super) workload_fingerprint: &'a str,
    pub(super) workload_fingerprint_complete: i64,
    pub(super) started_ms: i64,
    pub(super) pinned: i64,
    pub(super) reservation_json: &'a str,
    pub(super) authority_attempt_id: Option<&'a str>,
    pub(super) authority_execution_id: Option<&'a str>,
    pub(super) authority_ordinal: Option<i64>,
    pub(super) authority_task_id: Option<&'a str>,
    pub(super) authority_surface: Option<&'a str>,
    pub(super) authority_history_disposition: Option<i64>,
}

pub(super) fn history_persisted_bool(
    value: i64,
) -> Result<bool, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(LedgerError::new(R::Corruption)),
    }
}

pub(super) fn validate_persisted_reservation(
    row: PersistedReservationProjection<'_>,
    expected_attempt: Option<&bridge_core::ids::AttemptId>,
    expected_task: Option<&bridge_core::ids::TaskId>,
) -> Result<
    bridge_core::workflow_history::AttemptReservation,
    bridge_core::workflow_history::LedgerError,
> {
    use bridge_core::workflow_history::{
        AttemptReservation, LedgerError, LedgerUnavailableReason as R,
    };

    let corruption = || LedgerError::new(R::Corruption);
    let reservation = serde_json::from_str::<AttemptReservation>(row.reservation_json)
        .map_err(|_| corruption())?;
    reservation.validate().map_err(|_| corruption())?;

    let projected_fingerprint_complete = history_persisted_bool(row.workload_fingerprint_complete)?;
    let projected_pinned = history_persisted_bool(row.pinned)?;
    let reservation_task_id = reservation.task_id.as_ref().map(|value| value.as_str());
    let reservation_parent = reservation
        .identity
        .parent_attempt_id
        .as_ref()
        .map(|value| value.as_str());
    if expected_attempt.is_some_and(|expected| row.attempt_id != expected.as_str())
        || expected_task.is_some_and(|expected| row.task_id != Some(expected.as_str()))
        || reservation.identity.attempt_id.as_str() != row.attempt_id
        || reservation.identity.execution_id.as_str() != row.execution_id
        || reservation_parent != row.parent_attempt_id
        || i64::from(reservation.identity.ordinal) != row.ordinal
        || reservation_task_id != row.task_id
        || reservation.workflow != row.workflow
        || reservation.task_class != row.task_class
        || reservation.surface.as_str() != row.surface
        || reservation.policy != row.policy
        || reservation.workload_fingerprint != row.workload_fingerprint
        || reservation.workload_fingerprint_complete != projected_fingerprint_complete
        || reservation.started_ms != row.started_ms
        || reservation.pinned != projected_pinned
    {
        return Err(corruption());
    }

    if row.authority_attempt_id != Some(row.attempt_id)
        || row.authority_execution_id != Some(row.execution_id)
        || row.authority_ordinal != Some(row.ordinal)
        || row.authority_task_id != row.task_id
        || (row.authority_surface != Some(row.surface)
            && !(row.surface == "offline"
                && row.authority_surface == Some("served_task")
                && row.task_id == Some(row.execution_id)
                && row.ordinal == 0
                && row.parent_attempt_id.is_none()))
        || row.authority_history_disposition != Some(1)
    {
        return Err(corruption());
    }

    Ok(reservation)
}

pub(super) fn validate_structured_history_coherence(
    id: &bridge_core::ids::AttemptId,
    evidence: &bridge_core::workflow_history::AttemptStructuredEvidenceV1,
    require_complete: bool,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::execution_policy::{
        ControlEventIdV1, FanOutPolicyNameV1, FanOutPolicyV1, FrozenWorkflowControlsV1,
        NodePrimaryDispositionV1, NodeTerminalV1, PolicyNodeRefV1, PolicyTriggerV1,
    };
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    if evidence.reservation.reservation.identity.attempt_id != *id
        || (require_complete
            && evidence.node_terminals.len() != evidence.reservation.expected_node_count as usize)
    {
        return Err(LedgerError::new(R::Corruption));
    }
    let controls: FrozenWorkflowControlsV1 =
        serde_json::from_str(&evidence.reservation.controls_json)
            .map_err(|_| LedgerError::new(R::Corruption))?;
    let trigger = evidence
        .policy_trigger_json
        .as_deref()
        .map(|encoded| {
            PolicyTriggerV1::decode_canonical(encoded.as_bytes())
                .map_err(|_| LedgerError::new(R::Corruption))
        })
        .transpose()?;
    let mut trigger_mentions = 0_usize;
    let mut selected_terminal_valid = false;
    let mut qualifying_failure = false;
    let mut budget_stop = false;
    for persisted in &evidence.node_terminals {
        let admitted = evidence
            .reservation
            .node(&persisted.node)
            .ok_or_else(|| LedgerError::new(R::Corruption))?;
        if admitted.sorted_ordinal != persisted.sorted_ordinal {
            return Err(LedgerError::new(R::Corruption));
        }
        let terminal = NodeTerminalV1::decode_canonical(persisted.terminal_json.as_bytes())
            .map_err(|_| LedgerError::new(R::Corruption))?;
        budget_stop |= bridge_core::governance::is_budget_stop_terminal_v1(&terminal);
        qualifying_failure |= matches!(
            terminal.primary,
            NodePrimaryDispositionV1::Failed | NodePrimaryDispositionV1::TimedOut
        );
        if let Some(trigger_id) = terminal.policy_trigger_id.as_ref() {
            trigger_mentions = trigger_mentions.saturating_add(1);
            if let Some(trigger) = trigger.as_ref() {
                selected_terminal_valid |= trigger_id == &trigger.id
                    && trigger.node
                        == PolicyNodeRefV1::from_node_id(
                            persisted.sorted_ordinal,
                            persisted.node.as_str(),
                        )
                    && matches!(
                        terminal.primary,
                        NodePrimaryDispositionV1::Failed | NodePrimaryDispositionV1::TimedOut
                    );
            }
        }
    }
    match trigger {
        Some(trigger) => {
            let expected_grace = match controls.fan_out {
                FanOutPolicyV1::FixedGrace { grace_ms } => Some(grace_ms),
                FanOutPolicyV1::BoundedIndependent | FanOutPolicyV1::FailFast => None,
            };
            if matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent)
                || trigger.id != ControlEventIdV1::for_attempt(id, 0)
                || trigger.policy != FanOutPolicyNameV1::from(&controls.fan_out)
                || trigger.grace_ms != expected_grace
                || trigger_mentions != 1
                || !selected_terminal_valid
            {
                return Err(LedgerError::new(R::Corruption));
            }
        }
        None => {
            if trigger_mentions != 0
                || (require_complete
                    && qualifying_failure
                    && !budget_stop
                    && !matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent))
            {
                return Err(LedgerError::new(R::Corruption));
            }
        }
    }
    Ok(())
}

pub(super) fn structured_history_node_counts(
    evidence: &bridge_core::workflow_history::AttemptStructuredEvidenceV1,
) -> Result<bridge_core::workflow_history::NodeCounts, bridge_core::workflow_history::LedgerError> {
    use bridge_core::execution_policy::{
        NodeCleanupDispositionV1 as Cleanup, NodePrimaryDispositionV1 as Primary, NodeTerminalV1,
    };
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R, NodeCounts};

    let mut counts = NodeCounts::default();
    for persisted in &evidence.node_terminals {
        let terminal = NodeTerminalV1::decode_canonical(persisted.terminal_json.as_bytes())
            .map_err(|_| LedgerError::new(R::Corruption))?;
        let counter = match terminal.primary {
            Primary::Completed => Some(&mut counts.completed),
            Primary::Failed | Primary::TimedOut => Some(&mut counts.failed),
            Primary::CanceledWorkflow | Primary::CanceledPolicy | Primary::CanceledNode => {
                Some(&mut counts.canceled)
            }
            Primary::SkippedDependency | Primary::NotStartedPolicy | Primary::InterruptedLegacy => {
                None
            }
            Primary::Deadline => return Err(LedgerError::new(R::Corruption)),
        };
        if let Some(counter) = counter {
            *counter = counter
                .checked_add(1)
                .ok_or_else(|| LedgerError::new(R::Corruption))?;
        }
        if matches!(
            terminal.cleanup.disposition,
            Cleanup::Failed | Cleanup::UnknownLegacy
        ) {
            counts.cleanup_partial = counts
                .cleanup_partial
                .checked_add(1)
                .ok_or_else(|| LedgerError::new(R::Corruption))?;
        }
    }
    Ok(counts)
}

pub(super) fn load_structured_history_evidence(
    conn: &rusqlite::Connection,
    id: &bridge_core::ids::AttemptId,
) -> Result<
    Option<bridge_core::workflow_history::AttemptStructuredEvidenceV1>,
    bridge_core::workflow_history::LedgerError,
> {
    use bridge_core::workflow_history::{
        AttemptReservationV2, AttemptStructuredEvidenceV1, HistoryNodeTerminalV1, LedgerError,
        LedgerUnavailableReason as R, WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1,
    };

    let persisted: Option<PersistedStructuredHistoryRowV1> = conn
        .query_row(
            "SELECT evidence_schema_version, reservation_json,
                    structured_reservation_json, controls_json, controls_fingerprint,
                    expected_node_count, policy_trigger_json
             FROM workflow_attempt_summaries WHERE attempt_id=?1",
            rusqlite::params![id.as_str()],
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
        .optional()
        .map_err(|error| {
            if sqlite_persisted_value_is_invalid(&error) {
                LedgerError::new(R::Corruption)
            } else {
                history_error(&error)
            }
        })?;
    let Some((
        schema_version,
        reservation_json,
        structured_json,
        controls_json,
        controls_fingerprint,
        expected_node_count,
        policy_trigger_json,
    )) = persisted
    else {
        return Ok(None);
    };
    let node_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_node_terminals WHERE attempt_id=?1",
            rusqlite::params![id.as_str()],
            |row| row.get(0),
        )
        .map_err(|error| history_error(&error))?;
    if schema_version == 0 {
        if structured_json.is_some()
            || controls_json.is_some()
            || controls_fingerprint.is_some()
            || expected_node_count.is_some()
            || policy_trigger_json.is_some()
            || node_count != 0
        {
            return Err(LedgerError::new(R::Corruption));
        }
        return Ok(None);
    }
    if schema_version != i64::from(WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1) {
        return Err(LedgerError::new(R::Corruption));
    }
    let structured_json = structured_json.ok_or_else(|| LedgerError::new(R::Corruption))?;
    let structured: AttemptReservationV2 =
        serde_json::from_str(&structured_json).map_err(|_| LedgerError::new(R::Corruption))?;
    structured
        .validate()
        .map_err(|_| LedgerError::new(R::Corruption))?;
    let canonical_structured =
        serde_json::to_string(&structured).map_err(|_| LedgerError::new(R::Corruption))?;
    let canonical_reservation = serde_json::to_string(&structured.reservation)
        .map_err(|_| LedgerError::new(R::Corruption))?;
    if canonical_structured != structured_json
        || canonical_reservation != reservation_json
        || controls_json.as_deref() != Some(structured.controls_json.as_str())
        || controls_fingerprint.as_deref() != Some(structured.controls_fingerprint.as_str())
        || expected_node_count != Some(i64::from(structured.expected_node_count))
        || structured.reservation.identity.attempt_id != *id
        || node_count != i64::from(structured.expected_node_count)
    {
        return Err(LedgerError::new(R::Corruption));
    }

    let rows = {
        let mut statement = conn
            .prepare(
                "SELECT node_id, terminal_json, terminal_reserve
                 FROM workflow_attempt_node_terminals
                 WHERE attempt_id=?1 ORDER BY node_id",
            )
            .map_err(|error| history_error(&error))?;
        let rows = statement
            .query_map(rusqlite::params![id.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(|error| history_error(&error))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|error| {
            if sqlite_persisted_value_is_invalid(&error) {
                LedgerError::new(R::Corruption)
            } else {
                history_error(&error)
            }
        })?
    };
    if rows.len() != structured.nodes.len() {
        return Err(LedgerError::new(R::Corruption));
    }
    let placeholder = bridge_core::workflow_history::node_terminal_placeholder_v1();
    let mut node_terminals = Vec::with_capacity(rows.len());
    for (persisted, admitted) in rows.into_iter().zip(&structured.nodes) {
        let (node, terminal_json, terminal_reserve) = persisted;
        if node != admitted.node.as_str()
            || terminal_reserve
                != i64::try_from(bridge_core::execution_policy::MAX_NODE_TERMINAL_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Corruption))?
        {
            return Err(LedgerError::new(R::Corruption));
        }
        if terminal_json == placeholder {
            continue;
        }
        bridge_core::execution_policy::NodeTerminalV1::decode_canonical(terminal_json.as_bytes())
            .map_err(|_| LedgerError::new(R::Corruption))?;
        node_terminals.push(HistoryNodeTerminalV1 {
            node: admitted.node.clone(),
            sorted_ordinal: admitted.sorted_ordinal,
            terminal_json,
        });
    }
    let evidence = AttemptStructuredEvidenceV1 {
        reservation: structured,
        node_terminals,
        policy_trigger_json,
    };
    validate_structured_history_coherence(id, &evidence, false)?;
    Ok(Some(evidence))
}

pub(super) fn load_structured_history_evidence_v3(
    conn: &rusqlite::Connection,
    id: &bridge_core::ids::AttemptId,
) -> Result<
    Option<bridge_core::workflow_history::AttemptStructuredEvidenceV3>,
    bridge_core::workflow_history::LedgerError,
> {
    use bridge_core::workflow_history::{
        AttemptReservationV3, AttemptStructuredEvidenceV3, HistoryNodeTerminalV3, LedgerError,
        LedgerUnavailableReason as R, WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
    };

    let persisted: Option<PersistedStructuredHistoryRowV3> = conn
        .query_row(
            "SELECT evidence_schema_version, reservation_json,
                    structured_reservation_json, controls_json, controls_fingerprint,
                    expected_node_count
             FROM workflow_attempt_summaries WHERE attempt_id=?1",
            rusqlite::params![id.as_str()],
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
        .map_err(|error| {
            if sqlite_persisted_value_is_invalid(&error) {
                LedgerError::new(R::Corruption)
            } else {
                history_error(&error)
            }
        })?;
    let Some((
        schema_version,
        reservation_json,
        structured_json,
        controls_json,
        controls_fingerprint,
        expected_node_count,
    )) = persisted
    else {
        return Ok(None);
    };
    if schema_version == 0 || schema_version == 1 {
        return Ok(None);
    }
    if schema_version != i64::from(WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3) {
        return Err(LedgerError::new(R::Corruption));
    }
    let structured_json = structured_json.ok_or_else(|| LedgerError::new(R::Corruption))?;
    let structured: AttemptReservationV3 =
        serde_json::from_str(&structured_json).map_err(|_| LedgerError::new(R::Corruption))?;
    structured
        .validate()
        .map_err(|_| LedgerError::new(R::Corruption))?;
    let canonical_structured =
        serde_json::to_string(&structured).map_err(|_| LedgerError::new(R::Corruption))?;
    let canonical_reservation = serde_json::to_string(&structured.reservation)
        .map_err(|_| LedgerError::new(R::Corruption))?;
    if canonical_structured != structured_json
        || canonical_reservation != reservation_json
        || controls_json.as_deref() != Some(structured.controls_json.as_str())
        || controls_fingerprint.as_deref() != Some(structured.controls_fingerprint.as_str())
        || expected_node_count != Some(i64::from(structured.expected_node_count))
        || structured.reservation.identity.attempt_id != *id
    {
        return Err(LedgerError::new(R::Corruption));
    }

    let primary_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_node_primaries_v3 WHERE attempt_id=?1",
            rusqlite::params![id.as_str()],
            |row| row.get(0),
        )
        .map_err(|error| history_error(&error))?;
    let cleanup_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow_attempt_node_cleanups_v2 WHERE attempt_id=?1",
            rusqlite::params![id.as_str()],
            |row| row.get(0),
        )
        .map_err(|error| history_error(&error))?;
    if primary_count != i64::from(structured.expected_node_count)
        || cleanup_count != i64::from(structured.expected_node_count)
    {
        return Err(LedgerError::new(R::Corruption));
    }

    let rows = {
        let mut statement = conn
            .prepare(
                "SELECT p.node_id, p.primary_json, p.primary_reserve,
                        c.cleanup_json, c.cleanup_reserve
                 FROM workflow_attempt_node_primaries_v3 p
                 JOIN workflow_attempt_node_cleanups_v2 c
                   ON c.attempt_id=p.attempt_id AND c.node_id=p.node_id
                 WHERE p.attempt_id=?1 ORDER BY p.node_id",
            )
            .map_err(|error| history_error(&error))?;
        let rows = statement
            .query_map(rusqlite::params![id.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(|error| history_error(&error))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|error| {
            if sqlite_persisted_value_is_invalid(&error) {
                LedgerError::new(R::Corruption)
            } else {
                history_error(&error)
            }
        })?
    };
    if rows.len() != structured.nodes.len() {
        return Err(LedgerError::new(R::Corruption));
    }
    let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
    let mut node_terminals = Vec::new();
    for (persisted, admitted) in rows.into_iter().zip(&structured.nodes) {
        let (node, primary_json, primary_reserve, cleanup_json, cleanup_reserve) = persisted;
        if node != admitted.node.as_str()
            || primary_reserve
                != i64::try_from(bridge_core::execution_policy::MAX_NODE_PRIMARY_RECORD_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Corruption))?
            || cleanup_reserve
                != i64::try_from(bridge_core::execution_policy::MAX_NODE_CLEANUP_RECORD_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Corruption))?
        {
            return Err(LedgerError::new(R::Corruption));
        }
        let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
            cleanup_json.as_bytes(),
        )
        .map_err(|_| LedgerError::new(R::Corruption))?;
        cleanup
            .validate_for_attempt(id, &admitted.resource_flight_id)
            .map_err(|_| LedgerError::new(R::Corruption))?;
        if primary_json == placeholder {
            continue;
        }
        bridge_core::execution_policy::NodePrimaryRecordV3::decode_canonical(
            primary_json.as_bytes(),
        )
        .map_err(|_| LedgerError::new(R::Corruption))?;
        node_terminals.push(HistoryNodeTerminalV3 {
            node: admitted.node.clone(),
            sorted_ordinal: admitted.sorted_ordinal,
            primary_json,
            cleanup_json,
        });
    }
    Ok(Some(AttemptStructuredEvidenceV3 {
        reservation: structured,
        node_terminals,
    }))
}

#[derive(Clone, Copy)]
pub(super) struct ConfiguredV2Admission {
    pub(super) before: crate::history_accounting::MeasuredHistoryPagesV2,
    pub(super) regime: crate::history_accounting::JournalRegimeV2,
    pub(super) prior_wal_epoch: u64,
    pub(super) wal_reset_proven: bool,
    pub(super) migrated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ConfiguredV2TicketKey {
    pub(super) attempt_id: String,
    pub(super) kind: crate::history_accounting::MutationKindV2,
    pub(super) ordinal: u32,
}

impl ConfiguredV2TicketKey {
    pub(super) fn attempt(
        attempt_id: &bridge_core::ids::AttemptId,
        kind: crate::history_accounting::MutationKindV2,
        ordinal: u32,
    ) -> Self {
        Self {
            attempt_id: attempt_id.as_str().to_owned(),
            kind,
            ordinal,
        }
    }
}

#[derive(Clone)]
pub(super) struct ConfiguredV2Mutation {
    pub(super) before: crate::history_accounting::MeasuredHistoryPagesV2,
    pub(super) regime: crate::history_accounting::JournalRegimeV2,
    pub(super) prior_wal_epoch: u64,
    pub(super) wal_reset_proven: bool,
    pub(super) observed: Vec<(ConfiguredV2TicketKey, i64)>,
}

impl ConfiguredV2Mutation {
    pub(super) fn all_reserved(&self) -> bool {
        self.observed
            .iter()
            .all(|(_, state)| *state == crate::history_accounting::TICKET_STATE_RESERVED)
    }
}

impl SqliteStore {
    pub(super) fn with_serialized_history_write<T>(
        &self,
        operation: impl FnOnce(
            &mut rusqlite::Connection,
            bool,
        ) -> Result<T, bridge_core::workflow_history::LedgerError>,
    ) -> Result<T, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        let mut conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let mut guard = ConfiguredHistoryWriteGuard::begin(
            &mut conn,
            self.history_allocation_kind,
            self.configured_history_quarantined.clone(),
        )?;
        let reset_proven = guard.wal_reset_proven();
        let result = operation(guard.connection(), reset_proven);
        let restoration = guard.restore();
        match (result, restoration) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
    }

    pub(super) fn begin_configured_v2_mutation(
        &self,
        tx: &rusqlite::Transaction<'_>,
        keys: Vec<ConfiguredV2TicketKey>,
        wal_reset_proven: bool,
    ) -> Result<Option<ConfiguredV2Mutation>, bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(None);
        }
        if validate_history_allocation_schema(tx).map_err(|error| schema_migration_error(&error))?
            != HistoryAccountingSchema::V2
        {
            return Ok(None);
        }
        accounting::validate_auto_vacuum(tx)?;
        accounting::validate_only_main_writable_database(tx)?;
        let regime = accounting::journal_regime(tx)?;
        validate_tagged_history_allocation_v2(tx, HistoryAllocationKind::Configured, false)
            .map_err(|error| schema_migration_error(&error))?;
        let allocation =
            accounting::read_allocation_v2(tx)?.ok_or_else(|| LedgerError::new(R::Corruption))?;
        let before = accounting::measure_history_pages(tx)?;
        let tickets = accounting::read_mutation_tickets(tx)?;
        let mut observed = Vec::with_capacity(keys.len());
        for key in keys {
            let ticket = tickets
                .iter()
                .find(|ticket| {
                    ticket.attempt_id == key.attempt_id
                        && ticket.kind == key.kind
                        && ticket.ordinal == key.ordinal
                })
                .ok_or_else(|| LedgerError::new(R::Corruption))?;
            observed.push((key, ticket.state));
        }
        Ok(Some(ConfiguredV2Mutation {
            before,
            regime,
            prior_wal_epoch: allocation.wal_epoch,
            observed,
            wal_reset_proven,
        }))
    }

    pub(super) fn begin_configured_v2_dynamic_mutation(
        &self,
        tx: &rusqlite::Transaction<'_>,
        kind: crate::history_accounting::MutationKindV2,
        wal_reset_proven: bool,
    ) -> Result<Option<ConfiguredV2Mutation>, bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(None);
        }
        if validate_history_allocation_schema(tx).map_err(|error| schema_migration_error(&error))?
            != HistoryAccountingSchema::V2
        {
            return Ok(None);
        }
        accounting::validate_auto_vacuum(tx)?;
        accounting::validate_only_main_writable_database(tx)?;
        let regime = accounting::journal_regime(tx)?;
        validate_tagged_history_allocation_v2(tx, HistoryAllocationKind::Configured, false)
            .map_err(|error| schema_migration_error(&error))?;
        let allocation =
            accounting::read_allocation_v2(tx)?.ok_or_else(|| LedgerError::new(R::Corruption))?;
        let before = accounting::measure_history_pages(tx)?;
        let next_ordinal: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(ordinal), -1) + 1
                 FROM workflow_history_mutation_reserve
                 WHERE attempt_id=?1 AND mutation_kind=?2",
                rusqlite::params![accounting::OPERATOR_TICKET_OWNER, kind.code()],
                |row| row.get(0),
            )
            .map_err(|error| history_error(&error))?;
        let ordinal =
            u32::try_from(next_ordinal).map_err(|_| LedgerError::new(R::CapacityProtected))?;
        let zero = accounting::encode_u64(0);
        let inserted = tx
            .execute(
                "INSERT INTO workflow_history_mutation_reserve(
                     attempt_id, mutation_kind, ordinal, reserve, state)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    accounting::OPERATOR_TICKET_OWNER,
                    kind.code(),
                    next_ordinal,
                    zero.as_slice(),
                    accounting::TICKET_STATE_RESERVED,
                ],
            )
            .map_err(|error| history_error(&error))?;
        if inserted != 1 {
            return Err(LedgerError::new(R::Corruption));
        }

        let measured = accounting::measure_history_pages(tx)?;
        let maximum_post = before
            .pages
            .checked_mul(2)
            .and_then(|value| value.checked_add(2))
            .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
        if measured.page_size != before.page_size || measured.pages > maximum_post {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        let future =
            accounting::future_mutation_reserve(regime, measured.pages, measured.page_size)?;
        let future_blob = accounting::encode_u64(future);
        tx.execute(
            "UPDATE workflow_history_mutation_reserve SET reserve=?1 WHERE state=?2",
            rusqlite::params![future_blob.as_slice(), accounting::TICKET_STATE_RESERVED],
        )
        .map_err(|error| history_error(&error))?;
        if accounting::measure_history_pages(tx)? != measured {
            return Err(LedgerError::new(R::Corruption));
        }
        if wal_reset_proven {
            tx.execute(
                "UPDATE workflow_history_mutation_reserve SET state=?2 WHERE state=?1",
                rusqlite::params![
                    accounting::TICKET_STATE_WAL_DEBT,
                    accounting::TICKET_STATE_RETIRED,
                ],
            )
            .map_err(|error| history_error(&error))?;
        }
        let tickets = accounting::read_mutation_tickets(tx)?;
        let components = accounting::ticket_components(regime, &tickets)?;
        let transient = if regime == accounting::JournalRegimeV2::Rollback {
            components.transient_journal_reserve_bytes.max(future)
        } else {
            components.transient_journal_reserve_bytes
        };
        let live_charge = measured
            .bytes
            .checked_add(components.future_wal_reserve_bytes)
            .and_then(|value| value.checked_add(components.wal_debt_bytes))
            .and_then(|value| value.checked_add(components.maintenance_reserve_bytes))
            .and_then(|value| value.checked_add(transient))
            .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
        if live_charge > bridge_core::workflow_history::MAX_CHARGED_BYTES {
            return Err(LedgerError::new(R::CapacityProtected));
        }

        Ok(Some(ConfiguredV2Mutation {
            before,
            regime,
            prior_wal_epoch: allocation.wal_epoch,
            wal_reset_proven,
            observed: vec![(
                ConfiguredV2TicketKey {
                    attempt_id: accounting::OPERATOR_TICKET_OWNER.to_owned(),
                    kind,
                    ordinal,
                },
                accounting::TICKET_STATE_RESERVED,
            )],
        }))
    }

    pub(super) fn retain_one_configured_v2_attempt(
        &self,
        tx: &rusqlite::Transaction<'_>,
        victim: &bridge_core::ids::AttemptId,
        wal_reset_proven: bool,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        let maintenance: Vec<_> = accounting::read_mutation_tickets(tx)?
            .into_iter()
            .filter(|ticket| {
                ticket.attempt_id == accounting::MAINTENANCE_TICKET_OWNER
                    && ticket.kind == accounting::MutationKindV2::Retention
                    && ticket.state == accounting::TICKET_STATE_RESERVED
            })
            .collect();
        if maintenance.len() != 1 {
            return Err(LedgerError::new(R::Corruption));
        }
        let current = &maintenance[0];
        let current_key = ConfiguredV2TicketKey {
            attempt_id: accounting::MAINTENANCE_TICKET_OWNER.to_owned(),
            kind: accounting::MutationKindV2::Retention,
            ordinal: current.ordinal,
        };
        let mutation =
            self.begin_configured_v2_mutation(tx, vec![current_key.clone()], wal_reset_proven)?;
        let mutation = mutation.ok_or_else(|| LedgerError::new(R::Corruption))?;
        if !mutation.all_reserved() {
            return Err(LedgerError::new(R::Corruption));
        }

        let victim_tickets = accounting::read_mutation_tickets(tx)?
            .into_iter()
            .filter(|ticket| ticket.attempt_id == victim.as_str())
            .collect::<Vec<_>>();
        if victim_tickets.is_empty() {
            let schema_version: Option<i64> = tx
                .query_row(
                    "SELECT evidence_schema_version FROM workflow_attempt_summaries
                     WHERE attempt_id=?1",
                    rusqlite::params![victim.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| history_attempt_read_error(&error))?;
            // A V1 survivor migrated into the V2 allocation predates mutation
            // tickets. Only that coherent legacy shape may be reclaimed with
            // an empty ticket set; structured or absent victims remain corrupt.
            if schema_version != Some(0) || load_structured_history_evidence(tx, victim)?.is_some()
            {
                return Err(LedgerError::new(R::Corruption));
            }
        }
        let carried_debt =
            if mutation.regime == accounting::JournalRegimeV2::Wal && !wal_reset_proven {
                victim_tickets
                    .iter()
                    .filter(|ticket| ticket.state == accounting::TICKET_STATE_WAL_DEBT)
                    .try_fold(0_u64, |total, ticket| {
                        total
                            .checked_add(ticket.reserve)
                            .ok_or_else(|| LedgerError::new(R::CapacityProtected))
                    })?
            } else {
                0
            };
        let retained_debt = current
            .reserve
            .checked_add(carried_debt)
            .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
        let retained_debt_blob = accounting::encode_u64(retained_debt);
        let changed = tx
            .execute(
                "UPDATE workflow_history_mutation_reserve SET reserve=?4
                 WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=?3
                   AND state=?5",
                rusqlite::params![
                    accounting::MAINTENANCE_TICKET_OWNER,
                    accounting::MutationKindV2::Retention.code(),
                    i64::from(current.ordinal),
                    retained_debt_blob.as_slice(),
                    accounting::TICKET_STATE_RESERVED,
                ],
            )
            .map_err(|error| history_error(&error))?;
        if changed != 1 {
            return Err(LedgerError::new(R::Corruption));
        }

        let deleted_tickets = tx
            .execute(
                "DELETE FROM workflow_history_mutation_reserve WHERE attempt_id=?1",
                rusqlite::params![victim.as_str()],
            )
            .map_err(|error| history_error(&error))?;
        if deleted_tickets != victim_tickets.len() {
            return Err(LedgerError::new(R::Corruption));
        }
        let deleted = tx
            .execute(
                "DELETE FROM workflow_attempt_summaries
                 WHERE attempt_id=?1 AND status='terminal' AND pinned=0
                   AND cleanup_pending=0",
                rusqlite::params![victim.as_str()],
            )
            .map_err(|error| history_error(&error))?;
        if deleted != 1 {
            return Err(LedgerError::new(R::Corruption));
        }

        let next_ordinal = current
            .ordinal
            .checked_add(1)
            .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
        let zero = accounting::encode_u64(0);
        let inserted = tx
            .execute(
                "INSERT INTO workflow_history_mutation_reserve(
                     attempt_id, mutation_kind, ordinal, reserve, state)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    accounting::MAINTENANCE_TICKET_OWNER,
                    accounting::MutationKindV2::Retention.code(),
                    i64::from(next_ordinal),
                    zero.as_slice(),
                    accounting::TICKET_STATE_RESERVED,
                ],
            )
            .map_err(|error| history_error(&error))?;
        if inserted != 1 {
            return Err(LedgerError::new(R::Corruption));
        }
        self.finish_configured_v2_mutation(tx, Some(mutation), &[])
    }

    pub(super) fn finish_configured_v2_mutation(
        &self,
        tx: &rusqlite::Transaction<'_>,
        mutation: Option<ConfiguredV2Mutation>,
        retire: &[ConfiguredV2TicketKey],
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        let Some(mutation) = mutation else {
            return Ok(());
        };
        if !mutation.all_reserved() {
            return Err(LedgerError::new(R::Corruption));
        }
        let measured = accounting::measure_history_pages(tx)?;
        let maximum_post = mutation
            .before
            .pages
            .checked_mul(2)
            .and_then(|value| value.checked_add(2))
            .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
        if measured.page_size != mutation.before.page_size || measured.pages > maximum_post {
            return Err(LedgerError::new(R::CapacityProtected));
        }

        if mutation.wal_reset_proven {
            tx.execute(
                "UPDATE workflow_history_mutation_reserve SET state=?2 WHERE state=?1",
                rusqlite::params![
                    accounting::TICKET_STATE_WAL_DEBT,
                    accounting::TICKET_STATE_RETIRED,
                ],
            )
            .map_err(|error| history_error(&error))?;
        }

        let consumed_state = match mutation.regime {
            accounting::JournalRegimeV2::Wal => accounting::TICKET_STATE_WAL_DEBT,
            accounting::JournalRegimeV2::Rollback => accounting::TICKET_STATE_RETIRED,
        };
        for (key, _) in &mutation.observed {
            let changed = tx
                .execute(
                    "UPDATE workflow_history_mutation_reserve SET state=?5
                     WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=?3
                       AND state=?4",
                    rusqlite::params![
                        key.attempt_id,
                        key.kind.code(),
                        i64::from(key.ordinal),
                        accounting::TICKET_STATE_RESERVED,
                        consumed_state,
                    ],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Corruption));
            }
        }
        for key in retire {
            let changed = tx
                .execute(
                    "UPDATE workflow_history_mutation_reserve SET state=?5
                     WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=?3
                       AND state=?4",
                    rusqlite::params![
                        key.attempt_id,
                        key.kind.code(),
                        i64::from(key.ordinal),
                        accounting::TICKET_STATE_RESERVED,
                        accounting::TICKET_STATE_RETIRED,
                    ],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                let state: Option<i64> = tx
                    .query_row(
                        "SELECT state FROM workflow_history_mutation_reserve
                         WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=?3",
                        rusqlite::params![key.attempt_id, key.kind.code(), i64::from(key.ordinal),],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|error| history_error(&error))?;
                if !matches!(
                    state,
                    Some(accounting::TICKET_STATE_WAL_DEBT | accounting::TICKET_STATE_RETIRED)
                ) {
                    return Err(LedgerError::new(R::Corruption));
                }
            }
        }

        let future = accounting::future_mutation_reserve(
            mutation.regime,
            measured.pages,
            measured.page_size,
        )?;
        let future_blob = accounting::encode_u64(future);
        tx.execute(
            "UPDATE workflow_history_mutation_reserve
             SET reserve=?1 WHERE state=?2",
            rusqlite::params![future_blob.as_slice(), accounting::TICKET_STATE_RESERVED],
        )
        .map_err(|error| history_error(&error))?;
        let measured_after_values = accounting::measure_history_pages(tx)?;
        if measured_after_values != measured {
            return Err(LedgerError::new(R::Corruption));
        }

        let tickets = accounting::read_mutation_tickets(tx)?;
        let components = accounting::ticket_components(mutation.regime, &tickets)?;
        let (slots, terminals): (i64, i64) = tx
            .query_row(
                "SELECT COUNT(*),
                        SUM(CASE WHEN status='terminal' THEN 1 ELSE 0 END)
                 FROM workflow_attempt_summaries",
                [],
                |row| Ok((row.get(0)?, row.get::<_, Option<i64>>(1)?.unwrap_or(0))),
            )
            .map_err(|error| history_error(&error))?;
        let mut allocation = accounting::AllocationV2 {
            allocation_kind: accounting::ALLOCATION_KIND_CONFIGURED,
            allocation_state: accounting::ALLOCATION_STATE_READY,
            history_page_bytes: measured.bytes,
            future_wal_reserve_bytes: components.future_wal_reserve_bytes,
            wal_debt_bytes: components.wal_debt_bytes,
            maintenance_reserve_bytes: components.maintenance_reserve_bytes,
            transient_journal_reserve_bytes: components.transient_journal_reserve_bytes,
            charged_bytes: 0,
            slots_used: u64::try_from(slots).map_err(|_| LedgerError::new(R::Corruption))?,
            terminal_rows: u64::try_from(terminals).map_err(|_| LedgerError::new(R::Corruption))?,
            wal_epoch: mutation
                .prior_wal_epoch
                .checked_add(u64::from(
                    mutation.regime == accounting::JournalRegimeV2::Wal,
                ))
                .ok_or_else(|| LedgerError::new(R::CapacityProtected))?,
        };
        allocation.charged_bytes = allocation.checked_charge()?;
        if allocation.charged_bytes > bridge_core::workflow_history::MAX_CHARGED_BYTES {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        if mutation.regime == accounting::JournalRegimeV2::Rollback {
            let live_transient = components.transient_journal_reserve_bytes.max(future);
            let live_charge = measured
                .bytes
                .checked_add(components.future_wal_reserve_bytes)
                .and_then(|value| value.checked_add(components.wal_debt_bytes))
                .and_then(|value| value.checked_add(components.maintenance_reserve_bytes))
                .and_then(|value| value.checked_add(live_transient))
                .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
            if live_charge > bridge_core::workflow_history::MAX_CHARGED_BYTES {
                return Err(LedgerError::new(R::CapacityProtected));
            }
        }
        allocation.validate_shape(mutation.regime)?;
        accounting::write_allocation_v2(tx, &allocation)?;
        validate_tagged_history_allocation_v2(tx, HistoryAllocationKind::Configured, false)
            .map_err(|error| schema_migration_error(&error))?;
        Ok(())
    }

    pub(super) fn begin_configured_v2_admission(
        &self,
        tx: &rusqlite::Transaction<'_>,
        wal_reset_proven: bool,
    ) -> Result<Option<ConfiguredV2Admission>, bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(None);
        }
        note_configured_v2_admission_phase("begin_preflight");
        accounting::validate_auto_vacuum(tx)?;
        accounting::validate_only_main_writable_database(tx)?;
        let regime = accounting::journal_regime(tx)?;
        let schema = validate_history_allocation_schema(tx)
            .map_err(|error| schema_migration_error(&error))?;
        note_configured_v2_admission_phase("begin_measure_before");
        let before = accounting::measure_history_pages(tx)?;
        let (prior_wal_epoch, migrated) = match schema {
            HistoryAccountingSchema::V2 => {
                note_configured_v2_admission_phase("begin_validate_existing_v2");
                validate_tagged_history_allocation_v2(tx, HistoryAllocationKind::Configured, false)
                    .map_err(|error| schema_migration_error(&error))?;
                let epoch = accounting::read_allocation_v2(tx)?
                    .ok_or_else(|| LedgerError::new(R::Corruption))?
                    .wal_epoch;
                (epoch, false)
            }
            HistoryAccountingSchema::V1 => {
                note_configured_v2_admission_phase("begin_transition_v1");
                let active: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE status='active'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|error| history_error(&error))?;
                let tickets: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM workflow_history_mutation_reserve",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|error| history_error(&error))?;
                if active != 0 || tickets != 0 {
                    return Err(LedgerError::new(R::Migration));
                }
                tx.execute_batch(&format!(
                    "ALTER TABLE workflow_history_allocation
                         RENAME TO workflow_history_allocation_v1;
                     {};
                     DROP TABLE workflow_history_allocation_v1;",
                    accounting::CANONICAL_HISTORY_ALLOCATION_V2_DDL,
                ))
                .map_err(|error| history_error(&error))?;
                let zero = accounting::encode_u64(0);
                let inserted = tx
                    .execute(
                        "INSERT INTO workflow_history_allocation(
                             singleton, allocation_kind, allocation_state, accounting_version,
                             history_page_bytes, future_wal_reserve_bytes, wal_debt_bytes,
                             maintenance_reserve_bytes, transient_journal_reserve_bytes,
                             charged_bytes, slots_used, terminal_rows, wal_epoch)
                         VALUES(1, ?1, ?2, 2, ?3, ?3, ?3, ?3, ?3, ?3, ?3, ?3, ?3)",
                        rusqlite::params![
                            accounting::ALLOCATION_KIND_CONFIGURED,
                            accounting::ALLOCATION_STATE_MIGRATING,
                            zero.as_slice(),
                        ],
                    )
                    .map_err(|error| history_error(&error))?;
                if inserted != 1 {
                    return Err(LedgerError::new(R::Corruption));
                }
                (0, true)
            }
        };

        let zero = accounting::encode_u64(0);
        note_configured_v2_admission_phase("begin_maintenance_ticket");
        tx.execute(
            "INSERT INTO workflow_history_mutation_reserve(
                 attempt_id, mutation_kind, ordinal, reserve, state)
             VALUES(?1, ?2, 0, ?3, ?4)
             ON CONFLICT(attempt_id, mutation_kind, ordinal) DO NOTHING",
            rusqlite::params![
                accounting::MAINTENANCE_TICKET_OWNER,
                accounting::MutationKindV2::Retention.code(),
                zero.as_slice(),
                accounting::TICKET_STATE_RESERVED,
            ],
        )
        .map_err(|error| history_error(&error))?;
        if migrated {
            let changed = tx
                .execute(
                    "INSERT INTO workflow_history_mutation_reserve(
                         attempt_id, mutation_kind, ordinal, reserve, state)
                     VALUES(?1, ?2, 0, ?3, ?4)",
                    rusqlite::params![
                        accounting::OPERATOR_TICKET_OWNER,
                        accounting::MutationKindV2::Migration.code(),
                        zero.as_slice(),
                        accounting::TICKET_STATE_RESERVED,
                    ],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Corruption));
            }
        }
        Ok(Some(ConfiguredV2Admission {
            before,
            regime,
            prior_wal_epoch,
            wal_reset_proven,
            migrated,
        }))
    }

    pub(super) fn materialize_configured_v2_tickets(
        &self,
        tx: &rusqlite::Transaction<'_>,
        structured: &bridge_core::workflow_history::AttemptReservationV2,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::execution_policy::{FanOutPolicyV1, FrozenWorkflowControlsV1};
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(());
        }
        note_configured_v2_admission_phase("materialize_ticket_roster");
        let controls: FrozenWorkflowControlsV1 = serde_json::from_str(&structured.controls_json)
            .map_err(|_| LedgerError::new(R::Schema))?;
        let zero = accounting::encode_u64(0);
        let attempt = structured.reservation.identity.attempt_id.as_str();
        let mut insert = tx
            .prepare(
                "INSERT INTO workflow_history_mutation_reserve(
                     attempt_id, mutation_kind, ordinal, reserve, state)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
            )
            .map_err(|error| history_error(&error))?;
        let mut add = |kind: accounting::MutationKindV2,
                       ordinal: u32|
         -> Result<(), bridge_core::workflow_history::LedgerError> {
            let changed = insert
                .execute(rusqlite::params![
                    attempt,
                    kind.code(),
                    i64::from(ordinal),
                    zero.as_slice(),
                    accounting::TICKET_STATE_RESERVED,
                ])
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Corruption));
            }
            Ok(())
        };
        for kind in [
            accounting::MutationKindV2::Admission,
            accounting::MutationKindV2::PromptAcceptance,
            accounting::MutationKindV2::AttemptTerminal,
            accounting::MutationKindV2::CleanupSettlement,
            accounting::MutationKindV2::FinalActivity,
            accounting::MutationKindV2::BootReconciliation,
        ] {
            add(kind, 0)?;
        }
        if !matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent) {
            add(accounting::MutationKindV2::TriggerBarrier, 0)?;
        }
        for node in &structured.nodes {
            add(
                accounting::MutationKindV2::NodeTerminal,
                node.sorted_ordinal,
            )?;
        }
        Ok(())
    }

    pub(super) fn materialize_configured_v3_tickets(
        &self,
        tx: &rusqlite::Transaction<'_>,
        structured: &bridge_core::workflow_history::AttemptReservationV3,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::execution_policy::{FanOutPolicyV1, FrozenWorkflowControlsV1};
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        if self.history_allocation_kind != Some(HistoryAllocationKind::Configured) {
            return Ok(());
        }
        note_configured_v2_admission_phase("materialize_v3_ticket_roster");
        let controls: FrozenWorkflowControlsV1 = serde_json::from_str(&structured.controls_json)
            .map_err(|_| LedgerError::new(R::Schema))?;
        let zero = accounting::encode_u64(0);
        let attempt = structured.reservation.identity.attempt_id.as_str();
        let mut insert = tx
            .prepare(
                "INSERT INTO workflow_history_mutation_reserve(
                     attempt_id, mutation_kind, ordinal, reserve, state)
                 VALUES(?1, ?2, ?3, ?4, ?5)",
            )
            .map_err(|error| history_error(&error))?;
        let mut add = |kind: accounting::MutationKindV2,
                       ordinal: u32|
         -> Result<(), bridge_core::workflow_history::LedgerError> {
            let changed = insert
                .execute(rusqlite::params![
                    attempt,
                    kind.code(),
                    i64::from(ordinal),
                    zero.as_slice(),
                    accounting::TICKET_STATE_RESERVED,
                ])
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Corruption));
            }
            Ok(())
        };
        for kind in [
            accounting::MutationKindV2::Admission,
            accounting::MutationKindV2::PromptAcceptance,
            accounting::MutationKindV2::AttemptTerminal,
            accounting::MutationKindV2::FinalActivity,
            accounting::MutationKindV2::BootReconciliation,
        ] {
            add(kind, 0)?;
        }
        if !matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent) {
            add(accounting::MutationKindV2::TriggerBarrier, 0)?;
        }
        for node in &structured.nodes {
            add(
                accounting::MutationKindV2::NodeTerminal,
                node.sorted_ordinal,
            )?;
            add(
                accounting::MutationKindV2::CleanupSettlement,
                node.sorted_ordinal,
            )?;
        }
        Ok(())
    }

    pub(super) fn finish_configured_v2_admission(
        &self,
        tx: &rusqlite::Transaction<'_>,
        structured: &bridge_core::workflow_history::AttemptReservationV2,
        admission: Option<ConfiguredV2Admission>,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use crate::history_accounting as accounting;
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        let Some(admission) = admission else {
            return Ok(());
        };
        note_configured_v2_admission_phase("finish_measure");
        let measured = accounting::measure_history_pages(tx)?;
        if measured.page_size != admission.before.page_size {
            return Err(LedgerError::new(R::Corruption));
        }
        let future = accounting::future_mutation_reserve(
            admission.regime,
            measured.pages,
            measured.page_size,
        )?;
        let future_blob = accounting::encode_u64(future);
        note_configured_v2_admission_phase("finish_rebase_tickets");
        tx.execute(
            "UPDATE workflow_history_mutation_reserve
             SET reserve=?1 WHERE state=?2",
            rusqlite::params![future_blob.as_slice(), accounting::TICKET_STATE_RESERVED],
        )
        .map_err(|error| history_error(&error))?;

        let admission_reserve = accounting::admission_reserve(
            admission.regime,
            admission.before.pages,
            measured.pages,
            measured.page_size,
        )?;
        let admission_blob = accounting::encode_u64(admission_reserve);
        let consumed_state = match admission.regime {
            accounting::JournalRegimeV2::Wal => accounting::TICKET_STATE_WAL_DEBT,
            accounting::JournalRegimeV2::Rollback => accounting::TICKET_STATE_RETIRED,
        };
        if admission.wal_reset_proven {
            tx.execute(
                "UPDATE workflow_history_mutation_reserve SET state=?2 WHERE state=?1",
                rusqlite::params![
                    accounting::TICKET_STATE_WAL_DEBT,
                    accounting::TICKET_STATE_RETIRED,
                ],
            )
            .map_err(|error| history_error(&error))?;
        }
        note_configured_v2_admission_phase("finish_consume_admission");
        let changed = tx
            .execute(
                "UPDATE workflow_history_mutation_reserve
                 SET reserve=?4, state=?5
                 WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=0
                   AND state=?3",
                rusqlite::params![
                    structured.reservation.identity.attempt_id.as_str(),
                    accounting::MutationKindV2::Admission.code(),
                    accounting::TICKET_STATE_RESERVED,
                    admission_blob.as_slice(),
                    consumed_state,
                ],
            )
            .map_err(|error| history_error(&error))?;
        if changed != 1 {
            return Err(LedgerError::new(R::Corruption));
        }
        if admission.migrated {
            let changed = tx
                .execute(
                    "UPDATE workflow_history_mutation_reserve
                     SET reserve=?4, state=?5
                     WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=0
                       AND state=?3",
                    rusqlite::params![
                        accounting::OPERATOR_TICKET_OWNER,
                        accounting::MutationKindV2::Migration.code(),
                        accounting::TICKET_STATE_RESERVED,
                        admission_blob.as_slice(),
                        consumed_state,
                    ],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Corruption));
            }
        }
        note_configured_v2_admission_phase("finish_remeasure");
        let measured_after_values = accounting::measure_history_pages(tx)?;
        if measured_after_values != measured {
            return Err(LedgerError::new(R::Corruption));
        }
        note_configured_v2_admission_phase("finish_ticket_components");
        let tickets = accounting::read_mutation_tickets(tx)?;
        let components = accounting::ticket_components(admission.regime, &tickets)?;
        let (slots, terminals): (i64, i64) = tx
            .query_row(
                "SELECT COUNT(*),
                        SUM(CASE WHEN status='terminal' THEN 1 ELSE 0 END)
                 FROM workflow_attempt_summaries",
                [],
                |row| Ok((row.get(0)?, row.get::<_, Option<i64>>(1)?.unwrap_or(0))),
            )
            .map_err(|error| history_error(&error))?;
        let mut allocation = accounting::AllocationV2 {
            allocation_kind: accounting::ALLOCATION_KIND_CONFIGURED,
            allocation_state: accounting::ALLOCATION_STATE_READY,
            history_page_bytes: measured.bytes,
            future_wal_reserve_bytes: components.future_wal_reserve_bytes,
            wal_debt_bytes: components.wal_debt_bytes,
            maintenance_reserve_bytes: components.maintenance_reserve_bytes,
            transient_journal_reserve_bytes: components.transient_journal_reserve_bytes,
            charged_bytes: 0,
            slots_used: u64::try_from(slots).map_err(|_| LedgerError::new(R::Corruption))?,
            terminal_rows: u64::try_from(terminals).map_err(|_| LedgerError::new(R::Corruption))?,
            wal_epoch: admission
                .prior_wal_epoch
                .checked_add(u64::from(
                    admission.regime == accounting::JournalRegimeV2::Wal,
                ))
                .ok_or_else(|| LedgerError::new(R::CapacityProtected))?,
        };
        allocation.charged_bytes = allocation.checked_charge()?;
        if allocation.charged_bytes > bridge_core::workflow_history::MAX_CHARGED_BYTES {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        if admission.regime == accounting::JournalRegimeV2::Rollback {
            let live_transient = components
                .transient_journal_reserve_bytes
                .max(admission_reserve);
            let live_charge = measured
                .bytes
                .checked_add(components.future_wal_reserve_bytes)
                .and_then(|value| value.checked_add(components.wal_debt_bytes))
                .and_then(|value| value.checked_add(components.maintenance_reserve_bytes))
                .and_then(|value| value.checked_add(live_transient))
                .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
            if live_charge > bridge_core::workflow_history::MAX_CHARGED_BYTES {
                return Err(LedgerError::new(R::CapacityProtected));
            }
        }
        allocation.validate_shape(admission.regime)?;
        note_configured_v2_admission_phase("finish_write_allocation");
        accounting::write_allocation_v2(tx, &allocation)?;
        note_configured_v2_admission_phase("finish_validate_allocation");
        validate_tagged_history_allocation_v2(tx, HistoryAllocationKind::Configured, false)
            .map_err(|error| schema_migration_error(&error))?;
        Ok(())
    }
}

impl SqliteStore {
    pub(super) async fn reserve_history_internal(
        &self,
        row: &bridge_core::workflow_history::AttemptReservation,
        structured: Option<&bridge_core::workflow_history::AttemptReservationV2>,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, HISTORY_ATTACHMENT_CHARGE,
            MAX_CHARGED_BYTES, MAX_TERMINAL_JSON_BYTES, MAX_TERMINAL_ROWS,
            PERMANENT_IDENTITY_CHARGE, RESERVED_ROW_CHARGE, RETAINED_SUMMARY_CHARGE,
            RETENTION_DAYS,
        };
        row.validate()?;
        if structured.is_some_and(|structured| structured.reservation != *row) {
            return Err(LedgerError::new(R::Schema));
        }
        if let Some(structured) = structured {
            structured.validate()?;
        }
        let reservation_json =
            serde_json::to_string(row).map_err(|_| LedgerError::new(R::Schema))?;
        let structured_reservation_json = structured
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| LedgerError::new(R::Schema))?;
        let node_placeholder =
            structured.map(|_| bridge_core::workflow_history::node_terminal_placeholder_v1());
        let structured_payload_precheck = structured
            .map(|structured| {
                let fixed = structured_reservation_json
                    .as_ref()
                    .map_or(0_u64, |value| value.len() as u64)
                    .checked_add(structured.controls_json.len() as u64)
                    .and_then(|value| {
                        value.checked_add(structured.controls_fingerprint.len() as u64)
                    })
                    .ok_or_else(|| LedgerError::new(R::Schema))?;
                structured.nodes.iter().try_fold(fixed, |total, node| {
                    total
                        .checked_add(node.node.as_str().len() as u64)
                        .and_then(|value| {
                            value.checked_add(
                                bridge_core::execution_policy::MAX_NODE_TERMINAL_JSON_BYTES as u64,
                            )
                        })
                        .ok_or_else(|| LedgerError::new(R::Schema))
                })
            })
            .transpose()?
            .unwrap_or(0);
        let _admission_lease = self.acquire_history_admission_lease()?;
        #[cfg(test)]
        history_transaction_pause(
            self.history_path.as_deref(),
            HistoryTransactionPausePoint::Reserve,
        );
        self.checkpoint_and_verify_history_size()?;
        let lease_acquired = self.acquire_history_attempt_lease(&row.identity.attempt_id)?;
        enum ReservationTransaction {
            Admitted,
            Collected(bridge_core::ids::AttemptId),
        }
        let mut force_capacity_retention = false;
        let result = loop {
            let transaction_result = self.with_serialized_history_write(
                |conn, wal_reset_proven| -> Result<ReservationTransaction, LedgerError> {
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| history_error(&e))?;
                let configured_accounting_schema =
                    if self.history_allocation_kind == Some(HistoryAllocationKind::Configured) {
                        Some(
                            validate_history_allocation_schema(&tx)
                                .map_err(|error| schema_migration_error(&error))?,
                        )
                    } else {
                        None
                    };
                if configured_accounting_schema == Some(HistoryAccountingSchema::V2)
                    && structured.is_none()
                {
                    return Err(LedgerError::new(R::UnsupportedConfiguration));
                }
                if matches!(
                    row.surface,
                    bridge_core::workflow_history::ExecutionSurface::ServedTask
                        | bridge_core::workflow_history::ExecutionSurface::DirectUnary
                        | bridge_core::workflow_history::ExecutionSurface::Mcp
                        | bridge_core::workflow_history::ExecutionSurface::Smoke
                ) && row.task_id.as_ref().map(|task| task.as_str())
                    != Some(row.identity.execution_id.as_str())
                {
                    return Err(LedgerError::new(R::Schema));
                }
                let admitted: Option<(String, i64, Option<String>, String, i64)> = tx
                    .query_row(
                        "SELECT execution_id, ordinal, task_id, owner_surface, history_disposition
                     FROM attempt_identities WHERE attempt_id=?1",
                        rusqlite::params![row.identity.attempt_id.as_str()],
                        |record| {
                            Ok((
                                record.get(0)?,
                                record.get(1)?,
                                record.get(2)?,
                                record.get(3)?,
                                record.get(4)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|error| history_error(&error))?;
                // Only a pre-admitted primary candidate task reuses task custody.
                // Ordinary offline reservations retain their independent admission.
                let served = row.surface == bridge_core::workflow_history::ExecutionSurface::ServedTask
                    || (row.surface == bridge_core::workflow_history::ExecutionSurface::Offline
                        && row.task_id.as_ref().map(|task| task.as_str()) == Some(row.identity.execution_id.as_str())
                        && row.identity.ordinal == 0 && row.identity.parent_attempt_id.is_none()
                        && admitted.as_ref().is_some_and(|(_, _, _, surface, _)| surface == "served_task"));
                if served {
                    let exact = admitted.as_ref().is_some_and(
                        |(execution, ordinal, task_id, owner_surface, history_disposition)| {
                            execution == row.identity.execution_id.as_str()
                                && *ordinal == i64::from(row.identity.ordinal)
                                && task_id.as_deref()
                                    == row.task_id.as_ref().map(|task| task.as_str())
                                && owner_surface == "served_task"
                                && *history_disposition == 0
                        },
                    );
                    if !exact {
                        return Err(LedgerError::new(R::Collision));
                    }
                } else {
                    let ordinal_owner: Option<String> = tx
                        .query_row(
                            "SELECT attempt_id FROM attempt_identities
                         WHERE execution_id=?1 AND ordinal=?2",
                            rusqlite::params![
                                row.identity.execution_id.as_str(),
                                i64::from(row.identity.ordinal)
                            ],
                            |record| record.get(0),
                        )
                        .optional()
                        .map_err(|error| history_error(&error))?;
                    if admitted.is_some() || ordinal_owner.is_some() {
                        return Err(LedgerError::new(R::Collision));
                    }
                }
                let retained_served_locator = if served {
                    let task = row
                        .task_id
                        .as_ref()
                        .ok_or_else(|| LedgerError::new(R::Corruption))?;
                    let locator_json: Option<String> = tx
                        .query_row(
                            "SELECT locator_json FROM task_attempt_locators WHERE task_id=?1",
                            rusqlite::params![task.as_str()],
                            |record| record.get(0),
                        )
                        .optional()
                        .map_err(|error| {
                            if sqlite_persisted_value_is_invalid(&error) {
                                LedgerError::new(R::Corruption)
                            } else {
                                history_error(&error)
                            }
                        })?;
                    match locator_json {
                        Some(locator_json) => {
                            let locator: bridge_core::task_store::TaskAttemptLocator =
                                serde_json::from_str(&locator_json)
                                    .map_err(|_| LedgerError::new(R::Corruption))?;
                            let (
                                admitted_execution,
                                admitted_ordinal,
                                admitted_task,
                                admitted_surface,
                                admitted_disposition,
                            ) = admitted
                                .as_ref()
                                .ok_or_else(|| LedgerError::new(R::Corruption))?;
                            if !locator.belongs_to(task)
                                || locator.identity.attempt_id != row.identity.attempt_id
                                || locator.identity.execution_id != row.identity.execution_id
                                || locator.identity.execution_id.as_str() != admitted_execution
                                || locator.identity.ordinal != row.identity.ordinal
                                || i64::from(locator.identity.ordinal) != *admitted_ordinal
                                || admitted_task.as_deref() != Some(task.as_str())
                                || admitted_surface != "served_task"
                                || *admitted_disposition != 0
                                || locator.telemetry_unavailable.is_some()
                            {
                                return Err(LedgerError::new(R::Corruption));
                            }
                            Some(locator)
                        }
                        None if self.history_allocation_kind
                            == Some(HistoryAllocationKind::Configured) =>
                        {
                            return Err(LedgerError::new(R::Corruption));
                        }
                        None => {
                            let colocated_primary_task = tx
                                .query_row(
                                    "SELECT 1 FROM tasks WHERE id=?1",
                                    rusqlite::params![task.as_str()],
                                    |record| record.get::<_, i64>(0),
                                )
                                .optional()
                                .map_err(|error| history_error(&error))?
                                .is_some();
                            if colocated_primary_task {
                                return Err(LedgerError::new(R::Corruption));
                            }
                            None
                        }
                    }
                } else {
                    None
                };
                if retained_served_locator.as_ref().is_some_and(|locator| {
                    locator.identity.parent_attempt_id != row.identity.parent_attempt_id
                }) {
                    return commit_served_reservation_refusal(tx, row, R::Collision);
                }
                if let Some(parent) = row.identity.parent_attempt_id.as_ref() {
                    let prior: Option<(String, i64, String, Option<String>)> = tx
                        .query_row(
                            "SELECT execution_id, ordinal, status, task_id
                         FROM workflow_attempt_summaries WHERE attempt_id=?1",
                            rusqlite::params![parent.as_str()],
                            |record| {
                                Ok((
                                    record.get(0)?,
                                    record.get(1)?,
                                    record.get(2)?,
                                    record.get(3)?,
                                ))
                            },
                        )
                        .optional()
                        .map_err(|error| history_error(&error))?;
                    match prior {
                        Some((execution, ordinal, status, task_id)) => {
                            let expected_ordinal = ordinal.checked_add(1);
                            if execution != row.identity.execution_id.as_str()
                                || expected_ordinal != Some(i64::from(row.identity.ordinal))
                                || status != "terminal"
                                || task_id.as_deref()
                                    != row.task_id.as_ref().map(|task| task.as_str())
                            {
                                if served {
                                    return commit_served_reservation_refusal(
                                        tx,
                                        row,
                                        R::Collision,
                                    );
                                }
                                return Err(LedgerError::new(R::Collision));
                            }
                        }
                        None => {
                            let retained_parent: Option<(String, i64, Option<String>, i64)> = tx
                                .query_row(
                                    "SELECT execution_id, ordinal, task_id, history_disposition
                                     FROM attempt_identities WHERE attempt_id=?1",
                                    rusqlite::params![parent.as_str()],
                                    |record| {
                                        Ok((
                                            record.get(0)?,
                                            record.get(1)?,
                                            record.get(2)?,
                                            record.get(3)?,
                                        ))
                                    },
                                )
                                .optional()
                                .map_err(|error| history_error(&error))?;
                            let retained_parent_is_exact = served
                                || retained_parent.as_ref().is_some_and(
                                    |(execution, ordinal, task_id, disposition)| {
                                        execution == row.identity.execution_id.as_str()
                                            && ordinal.checked_add(1)
                                                == Some(i64::from(row.identity.ordinal))
                                            && task_id.as_deref()
                                                == row.task_id.as_ref().map(|task| task.as_str())
                                            && *disposition == 1
                                    },
                                );
                            if !retained_parent_is_exact {
                                if served {
                                    return commit_served_reservation_refusal(
                                        tx,
                                        row,
                                        R::Collision,
                                    );
                                }
                                return Err(LedgerError::new(R::Collision));
                            }
                        }
                    }
                } else {
                    let existing: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM workflow_attempt_summaries WHERE execution_id=?1",
                            rusqlite::params![row.identity.execution_id.as_str()],
                            |record| record.get(0),
                        )
                        .map_err(|error| history_error(&error))?;
                    if existing != 0 {
                        if served {
                            return commit_served_reservation_refusal(tx, row, R::Collision);
                        }
                        return Err(LedgerError::new(R::Collision));
                    }
                }
                let cutoff = row
                    .started_ms
                    .saturating_sub(RETENTION_DAYS * 24 * 60 * 60 * 1000);
                let expired = {
                    let mut statement = tx
                        .prepare(
                            "SELECT attempt_id, charged_bytes FROM workflow_attempt_summaries
                         WHERE status='terminal' AND pinned=0 AND cleanup_pending=0
                           AND completed_ms < ?1
                         ORDER BY completed_ms, attempt_id LIMIT 1",
                        )
                        .map_err(|error| history_error(&error))?;
                    let rows = statement
                        .query_map(rusqlite::params![cutoff], |record| {
                            Ok((record.get::<_, String>(0)?, record.get::<_, i64>(1)?))
                        })
                        .map_err(|error| history_error(&error))?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|error| history_error(&error))?
                };
                if configured_accounting_schema == Some(HistoryAccountingSchema::V2) {
                    if let Some((attempt_id, _)) = expired.first() {
                        let attempt_id = bridge_core::ids::AttemptId::parse(attempt_id.clone())
                            .map_err(|_| LedgerError::new(R::Corruption))?;
                        self.retain_one_configured_v2_attempt(
                            &tx,
                            &attempt_id,
                            wal_reset_proven,
                        )?;
                        #[cfg(test)]
                        history_mutation_failpoint(
                            self.history_path.as_deref(),
                            &attempt_id,
                            HistoryMutationFailpointKind::RetentionIo,
                        )?;
                        tx.commit().map_err(|error| history_error(&error))?;
                        return Ok(ReservationTransaction::Collected(attempt_id));
                    }
                }
                if let Some((attempt_id, charged_bytes)) = expired
                    .into_iter()
                    .next()
                    .filter(|_| {
                        configured_accounting_schema != Some(HistoryAccountingSchema::V2)
                    })
                {
                    let attempt_id = bridge_core::ids::AttemptId::parse(attempt_id)
                        .map_err(|_| LedgerError::new(R::Corruption))?;
                    let charged_bytes = u64::try_from(charged_bytes)
                        .map_err(|_| LedgerError::new(R::Corruption))?;
                    self.credit_configured_slot(&tx, true)?;
                    let changed = tx
                        .execute(
                            "DELETE FROM workflow_attempt_summaries
                         WHERE attempt_id=?1 AND status='terminal' AND pinned=0
                           AND cleanup_pending=0",
                            rusqlite::params![attempt_id.as_str()],
                        )
                        .map_err(|error| history_error(&error))?;
                    if changed != 1 {
                        return Err(LedgerError::new(R::Corruption));
                    }
                    let _ = charged_bytes;
                    #[cfg(test)]
                    history_mutation_failpoint(
                        self.history_path.as_deref(),
                        &attempt_id,
                        HistoryMutationFailpointKind::RetentionIo,
                    )?;
                    tx.commit().map_err(|error| history_error(&error))?;
                    return Ok(ReservationTransaction::Collected(attempt_id));
                }

                let configured_fits = if self.history_allocation_kind
                    == Some(HistoryAllocationKind::Configured)
                    && structured.is_some()
                {
                    !force_capacity_retention
                } else {
                    self.configured_allocation_has_capacity(&tx)?
                };
                let allocated_rows: i64 = tx
                    .query_row("SELECT COUNT(*) FROM workflow_attempt_summaries", [], |r| {
                        r.get(0)
                    })
                    .map_err(|e| history_error(&e))?;
                let charged: i64 = tx
                    .query_row(
                        "SELECT COALESCE(SUM(charged_bytes), 0) FROM workflow_attempt_summaries",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| history_error(&e))?;
                let identity_rows: i64 = tx
                    .query_row("SELECT COUNT(*) FROM attempt_identities", [], |record| {
                        record.get(0)
                    })
                    .map_err(|error| history_error(&error))?;
                let allocated_rows =
                    u64::try_from(allocated_rows).map_err(|_| LedgerError::new(R::Corruption))?;
                let charged =
                    u64::try_from(charged).map_err(|_| LedgerError::new(R::Corruption))?;
                let identity_rows =
                    u64::try_from(identity_rows).map_err(|_| LedgerError::new(R::Corruption))?;
                let incoming_identities = u64::from(!served);
                let authority_charge = identity_rows
                    .saturating_add(incoming_identities)
                    .saturating_mul(PERMANENT_IDENTITY_CHARGE);
                let logical_fits =
                    if self.history_allocation_kind == Some(HistoryAllocationKind::Configured) {
                        configured_fits
                    } else {
                        charged
                            .saturating_add(RESERVED_ROW_CHARGE)
                            .saturating_add(authority_charge)
                            <= MAX_CHARGED_BYTES
                    };
                let physical_charge = RESERVED_ROW_CHARGE
                    .saturating_add(incoming_identities.saturating_mul(PERMANENT_IDENTITY_CHARGE))
                    .saturating_add(structured_payload_precheck);
                let page_size: i64 = tx
                    .query_row("PRAGMA page_size", [], |record| record.get(0))
                    .map_err(|error| history_error(&error))?;
                let page_size =
                    u64::try_from(page_size).map_err(|_| LedgerError::new(R::Corruption))?;
                let rewrite_provision = u64::try_from(MAX_TERMINAL_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Schema))?
                    .saturating_add(page_size.saturating_mul(4));
                let physical_fits = self
                    .history_growth_fits(&tx, physical_charge.saturating_add(rewrite_provision))?;
                if !(allocated_rows < MAX_TERMINAL_ROWS && logical_fits && physical_fits) {
                    let victim: Option<(String, i64)> = tx
                        .query_row(
                            "SELECT attempt_id, charged_bytes FROM workflow_attempt_summaries
                         WHERE status='terminal' AND pinned=0 AND cleanup_pending=0
                         ORDER BY completed_ms, attempt_id LIMIT 1",
                            [],
                            |record| Ok((record.get(0)?, record.get(1)?)),
                        )
                        .optional()
                        .map_err(|e| history_error(&e))?;
                    let Some((victim, victim_charge)) = victim else {
                        if served {
                            return commit_served_reservation_refusal(
                                tx,
                                row,
                                R::CapacityProtected,
                            );
                        }
                        return Err(LedgerError::new(R::CapacityProtected));
                    };
                    let victim = bridge_core::ids::AttemptId::parse(victim)
                        .map_err(|_| LedgerError::new(R::Corruption))?;
                    let victim_charge = u64::try_from(victim_charge)
                        .map_err(|_| LedgerError::new(R::Corruption))?;
                    if configured_accounting_schema == Some(HistoryAccountingSchema::V2) {
                        self.retain_one_configured_v2_attempt(
                            &tx,
                            &victim,
                            wal_reset_proven,
                        )?;
                    } else {
                        self.credit_configured_slot(&tx, true)?;
                        let changed = tx
                            .execute(
                                "DELETE FROM workflow_attempt_summaries
                             WHERE attempt_id=?1 AND status='terminal' AND pinned=0
                               AND cleanup_pending=0",
                                rusqlite::params![victim.as_str()],
                            )
                            .map_err(|e| history_error(&e))?;
                        if changed != 1 {
                            return Err(LedgerError::new(R::Corruption));
                        }
                    }
                    let _ = victim_charge;
                    #[cfg(test)]
                    history_mutation_failpoint(
                        self.history_path.as_deref(),
                        &victim,
                        HistoryMutationFailpointKind::RetentionIo,
                    )?;
                    tx.commit().map_err(|error| history_error(&error))?;
                    return Ok(ReservationTransaction::Collected(victim));
                }

                let configured_v2_admission = if structured.is_some() {
                    self.begin_configured_v2_admission(&tx, wal_reset_proven)?
                } else {
                    None
                };
                if served {
                    let changed = tx
                        .execute(
                            "UPDATE attempt_identities SET history_disposition=1
                         WHERE attempt_id=?1 AND execution_id=?2 AND ordinal=?3
                           AND task_id=?4 AND owner_surface='served_task'
                           AND history_disposition=0",
                            rusqlite::params![
                                row.identity.attempt_id.as_str(),
                                row.identity.execution_id.as_str(),
                                i64::from(row.identity.ordinal),
                                row.task_id.as_ref().map(|task| task.as_str())
                            ],
                        )
                        .map_err(|error| history_error(&error))?;
                    if changed != 1 {
                        return Err(LedgerError::new(R::Collision));
                    }
                } else {
                    tx.execute(
                        "INSERT INTO attempt_identities(
                         attempt_id, execution_id, ordinal, task_id,
                         owner_surface, history_disposition)
                     VALUES(?1, ?2, ?3, ?4, ?5, 1)",
                        rusqlite::params![
                            row.identity.attempt_id.as_str(),
                            row.identity.execution_id.as_str(),
                            i64::from(row.identity.ordinal),
                            row.task_id.as_ref().map(|task| task.as_str()),
                            row.surface.as_str()
                        ],
                    )
                    .map_err(|error| {
                        if matches!(
                            error,
                            rusqlite::Error::SqliteFailure(
                                rusqlite::ffi::Error {
                                    code: rusqlite::ErrorCode::ConstraintViolation,
                                    ..
                                },
                                _
                            )
                        ) {
                            LedgerError::new(R::Collision)
                        } else {
                            history_error(&error)
                        }
                    })?;
                }
                let result = tx.execute(
                    "INSERT INTO workflow_attempt_summaries(
                attempt_id, execution_id, parent_attempt_id, ordinal, task_id,
                workflow, task_class, surface, policy, workload_fingerprint,
                workload_fingerprint_complete, started_ms, status, prompt_acceptance,
                pinned, charged_bytes, reservation_json, terminal_reserve,
                evidence_schema_version, structured_reservation_json, controls_json,
                controls_fingerprint, expected_node_count, policy_trigger_json)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,'active',?13,?14,?15,?16,
                    zeroblob(?17),?18,?19,?20,?21,?22,NULL)",
                    rusqlite::params![
                        row.identity.attempt_id.as_str(),
                        row.identity.execution_id.as_str(),
                        row.identity.parent_attempt_id.as_ref().map(|v| v.as_str()),
                        i64::from(row.identity.ordinal),
                        row.task_id.as_ref().map(|v| v.as_str()),
                        row.workflow,
                        row.task_class,
                        row.surface.as_str(),
                        row.policy,
                        row.workload_fingerprint,
                        row.workload_fingerprint_complete,
                        row.started_ms,
                        row.prompt_acceptance,
                        row.pinned,
                        RETAINED_SUMMARY_CHARGE as i64,
                        reservation_json,
                        i64::try_from(MAX_TERMINAL_JSON_BYTES)
                            .map_err(|_| LedgerError::new(R::Schema))?,
                        structured.map_or(0_i64, |_| {
                            i64::from(
                                bridge_core::workflow_history::WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1,
                            )
                        }),
                        structured_reservation_json.as_deref(),
                        structured.map(|value| value.controls_json.as_str()),
                        structured.map(|value| value.controls_fingerprint.as_str()),
                        structured.map(|value| i64::from(value.expected_node_count)),
                    ],
                );
                match result {
                    Ok(_) => {
                        if let Some(structured) = structured {
                            let placeholder = node_placeholder
                                .as_deref()
                                .ok_or_else(|| LedgerError::new(R::Schema))?;
                            let mut insert = tx
                                .prepare(
                                    "INSERT INTO workflow_attempt_node_terminals(
                                         attempt_id, node_id, terminal_json, terminal_reserve)
                                     VALUES(?1, ?2, ?3, ?4)",
                                )
                                .map_err(|error| history_error(&error))?;
                            for node in &structured.nodes {
                                let changed = insert
                                    .execute(rusqlite::params![
                                        row.identity.attempt_id.as_str(),
                                        node.node.as_str(),
                                        placeholder,
                                        i64::try_from(
                                            bridge_core::execution_policy::MAX_NODE_TERMINAL_JSON_BYTES
                                        )
                                        .map_err(|_| LedgerError::new(R::Schema))?,
                                    ])
                                    .map_err(|error| history_error(&error))?;
                                if changed != 1 {
                                    return Err(LedgerError::new(R::Corruption));
                                }
                            }
                            drop(insert);
                            self.materialize_configured_v2_tickets(&tx, structured)?;
                        }
                        tx.execute(
                            "INSERT INTO workflow_history_attachment(attempt_id, charged_bytes)
                         VALUES(?1, ?2)",
                            rusqlite::params![
                                row.identity.attempt_id.as_str(),
                                i64::try_from(HISTORY_ATTACHMENT_CHARGE)
                                    .map_err(|_| LedgerError::new(R::Schema))?
                            ],
                        )
                        .map_err(|error| history_error(&error))?;
                        if !self.history_growth_fits(&tx, 0)? {
                            return Err(LedgerError::new(R::CapacityProtected));
                        }
                        #[cfg(test)]
                        history_mutation_failpoint(
                            self.history_path.as_deref(),
                            &row.identity.attempt_id,
                            HistoryMutationFailpointKind::AdmissionCapacity,
                        )?;
                        if let Some(structured) = structured {
                            self.finish_configured_v2_admission(
                                &tx,
                                structured,
                                configured_v2_admission,
                            )?;
                        } else {
                            self.debit_configured_slot(&tx)?;
                        }
                        self.ensure_terminal_rewrite_headroom(&tx)?;
                        #[cfg(test)]
                        history_mutation_failpoint(
                            self.history_path.as_deref(),
                            &row.identity.attempt_id,
                            HistoryMutationFailpointKind::AdmissionIo,
                        )?;
                        tx.commit().map_err(|e| history_error(&e))?;
                        Ok(ReservationTransaction::Admitted)
                    }
                    Err(rusqlite::Error::SqliteFailure(err, _))
                        if err.code == rusqlite::ErrorCode::ConstraintViolation =>
                    {
                        Err(LedgerError::new(R::Collision))
                    }
                    Err(error) => Err(history_error(&error)),
                }
            });
            match transaction_result {
                Ok(ReservationTransaction::Collected(victim)) => {
                    force_capacity_retention = false;
                    if let Err(error) = self.remove_history_attempt_lock_file(&victim) {
                        break Err(error);
                    }
                    if let Err(error) = self.checkpoint_and_verify_history_size() {
                        break Err(error);
                    }
                }
                Err(error)
                    if structured.is_some()
                        && self.history_allocation_kind
                            == Some(HistoryAllocationKind::Configured)
                        && error.reason == R::CapacityProtected
                        && !force_capacity_retention =>
                {
                    // Exact V2 charge is knowable only after materialization. Roll that
                    // transaction back, then force the existing one-victim maintenance path
                    // before retrying admission. Each loop either commits one deletion or
                    // refuses, so an intrinsically oversized attempt cannot spin in place.
                    force_capacity_retention = true;
                }
                outcome => break outcome,
            }
        };
        match result {
            Ok(ReservationTransaction::Admitted) => {
                self.checkpoint_after_committed_history_mutation("reserve");
                Ok(())
            }
            Ok(ReservationTransaction::Collected(_)) => {
                unreachable!("a committed retention victim always restarts admission")
            }
            Err(error) => {
                if lease_acquired {
                    if let Err(cleanup_error) =
                        self.release_history_attempt_lease(&row.identity.attempt_id)
                    {
                        tracing::warn!(
                            target: "bridge_store::sqlite",
                            attempt = row.identity.attempt_id.as_str(),
                            reason = cleanup_error.reason.as_str(),
                            "failed reservation lease cleanup deferred"
                        );
                    }
                }
                Err(error)
            }
        }
    }
}

#[async_trait::async_trait]
impl bridge_core::workflow_history::WorkflowHistoryStore for SqliteStore {
    async fn reserve(
        &self,
        row: &bridge_core::workflow_history::AttemptReservation,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        self.reserve_history_internal(row, None).await
    }

    async fn reserve_v2(
        &self,
        row: &bridge_core::workflow_history::AttemptReservationV2,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        row.validate()?;
        self.reserve_history_internal(&row.reservation, Some(row))
            .await
    }

    async fn reserve_v3(
        &self,
        row: &bridge_core::workflow_history::AttemptReservationV3,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, HISTORY_ATTACHMENT_CHARGE,
            MAX_TERMINAL_JSON_BYTES, RETAINED_SUMMARY_CHARGE, WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
        };
        row.validate()?;
        let reservation_json =
            serde_json::to_string(&row.reservation).map_err(|_| LedgerError::new(R::Schema))?;
        let structured_json =
            serde_json::to_string(row).map_err(|_| LedgerError::new(R::Schema))?;
        let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
        let cleanup_rows = row
            .nodes
            .iter()
            .map(|node| {
                let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::pending(
                    node.resource_flight_id.clone(),
                );
                String::from_utf8(
                    cleanup
                        .encode_canonical()
                        .map_err(|_| LedgerError::new(R::Schema))?,
                )
                .map_err(|_| LedgerError::new(R::Schema))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let v2_finish_row = bridge_core::workflow_history::AttemptReservationV2 {
            schema_version: bridge_core::workflow_history::WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1,
            reservation: row.reservation.clone(),
            controls_json: row.controls_json.clone(),
            controls_fingerprint: row.controls_fingerprint.clone(),
            expected_node_count: row.expected_node_count,
            nodes: row
                .nodes
                .iter()
                .map(
                    |node| bridge_core::workflow_history::HistoryNodeReservationV1 {
                        node: node.node.clone(),
                        sorted_ordinal: node.sorted_ordinal,
                    },
                )
                .collect(),
        };

        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        let lease_acquired =
            self.acquire_history_attempt_lease(&row.reservation.identity.attempt_id)?;
        let result = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let configured_v2_admission =
                self.begin_configured_v2_admission(&tx, wal_reset_proven)?;
            if row.reservation.surface
                == bridge_core::workflow_history::ExecutionSurface::ServedTask
            {
                let changed = tx
                    .execute(
                        "UPDATE attempt_identities SET history_disposition=1
                         WHERE attempt_id=?1 AND execution_id=?2 AND ordinal=?3
                           AND task_id=?4 AND owner_surface='served_task'
                           AND history_disposition=0",
                        rusqlite::params![
                            row.reservation.identity.attempt_id.as_str(),
                            row.reservation.identity.execution_id.as_str(),
                            i64::from(row.reservation.identity.ordinal),
                            row.reservation.task_id.as_ref().map(|task| task.as_str())
                        ],
                    )
                    .map_err(|error| history_error(&error))?;
                if changed != 1 {
                    return Err(LedgerError::new(R::Collision));
                }
            } else {
                tx.execute(
                    "INSERT INTO attempt_identities(
                         attempt_id, execution_id, ordinal, task_id,
                         owner_surface, history_disposition)
                     VALUES(?1, ?2, ?3, ?4, ?5, 1)",
                    rusqlite::params![
                        row.reservation.identity.attempt_id.as_str(),
                        row.reservation.identity.execution_id.as_str(),
                        i64::from(row.reservation.identity.ordinal),
                        row.reservation.task_id.as_ref().map(|task| task.as_str()),
                        row.reservation.surface.as_str()
                    ],
                )
                .map_err(|error| {
                    if matches!(
                        error,
                        rusqlite::Error::SqliteFailure(
                            rusqlite::ffi::Error {
                                code: rusqlite::ErrorCode::ConstraintViolation,
                                ..
                            },
                            _
                        )
                    ) {
                        LedgerError::new(R::Collision)
                    } else {
                        history_error(&error)
                    }
                })?;
            }
            tx.execute(
                "INSERT INTO workflow_attempt_summaries(
                    attempt_id, execution_id, parent_attempt_id, ordinal, task_id,
                    workflow, task_class, surface, policy, workload_fingerprint,
                    workload_fingerprint_complete, started_ms, status, prompt_acceptance,
                    pinned, charged_bytes, reservation_json, terminal_reserve,
                    evidence_schema_version, structured_reservation_json, controls_json,
                    controls_fingerprint, expected_node_count, policy_trigger_json)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,'active',?13,?14,?15,?16,
                        zeroblob(?17),?18,?19,?20,?21,?22,NULL)",
                rusqlite::params![
                    row.reservation.identity.attempt_id.as_str(),
                    row.reservation.identity.execution_id.as_str(),
                    row.reservation
                        .identity
                        .parent_attempt_id
                        .as_ref()
                        .map(|v| v.as_str()),
                    i64::from(row.reservation.identity.ordinal),
                    row.reservation.task_id.as_ref().map(|v| v.as_str()),
                    row.reservation.workflow,
                    row.reservation.task_class,
                    row.reservation.surface.as_str(),
                    row.reservation.policy,
                    row.reservation.workload_fingerprint,
                    row.reservation.workload_fingerprint_complete,
                    row.reservation.started_ms,
                    row.reservation.prompt_acceptance,
                    row.reservation.pinned,
                    RETAINED_SUMMARY_CHARGE as i64,
                    reservation_json,
                    i64::try_from(MAX_TERMINAL_JSON_BYTES)
                        .map_err(|_| LedgerError::new(R::Schema))?,
                    i64::from(WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3),
                    structured_json,
                    row.controls_json,
                    row.controls_fingerprint,
                    i64::from(row.expected_node_count),
                ],
            )
            .map_err(|error| {
                if matches!(
                    error,
                    rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error {
                            code: rusqlite::ErrorCode::ConstraintViolation,
                            ..
                        },
                        _
                    )
                ) {
                    LedgerError::new(R::Collision)
                } else {
                    history_error(&error)
                }
            })?;
            let mut insert_primary = tx
                .prepare(
                    "INSERT INTO workflow_attempt_node_primaries_v3(
                         attempt_id, node_id, primary_json, primary_reserve)
                     VALUES(?1, ?2, ?3, ?4)",
                )
                .map_err(|error| history_error(&error))?;
            let mut insert_cleanup = tx
                .prepare(
                    "INSERT INTO workflow_attempt_node_cleanups_v2(
                         attempt_id, node_id, cleanup_json, cleanup_reserve)
                     VALUES(?1, ?2, ?3, ?4)",
                )
                .map_err(|error| history_error(&error))?;
            for (node, cleanup_json) in row.nodes.iter().zip(&cleanup_rows) {
                let primary_changed = insert_primary
                    .execute(rusqlite::params![
                        row.reservation.identity.attempt_id.as_str(),
                        node.node.as_str(),
                        placeholder.as_str(),
                        i64::try_from(
                            bridge_core::execution_policy::MAX_NODE_PRIMARY_RECORD_JSON_BYTES,
                        )
                        .map_err(|_| LedgerError::new(R::Schema))?,
                    ])
                    .map_err(|error| history_error(&error))?;
                let cleanup_changed = insert_cleanup
                    .execute(rusqlite::params![
                        row.reservation.identity.attempt_id.as_str(),
                        node.node.as_str(),
                        cleanup_json,
                        i64::try_from(
                            bridge_core::execution_policy::MAX_NODE_CLEANUP_RECORD_JSON_BYTES,
                        )
                        .map_err(|_| LedgerError::new(R::Schema))?,
                    ])
                    .map_err(|error| history_error(&error))?;
                if primary_changed != 1 || cleanup_changed != 1 {
                    return Err(LedgerError::new(R::Corruption));
                }
            }
            drop(insert_primary);
            drop(insert_cleanup);
            self.materialize_configured_v3_tickets(&tx, row)?;
            tx.execute(
                "INSERT INTO workflow_history_attachment(attempt_id, charged_bytes)
                 VALUES(?1, ?2)",
                rusqlite::params![
                    row.reservation.identity.attempt_id.as_str(),
                    i64::try_from(HISTORY_ATTACHMENT_CHARGE)
                        .map_err(|_| LedgerError::new(R::Schema))?
                ],
            )
            .map_err(|error| history_error(&error))?;
            if !self.history_growth_fits(&tx, 0)? {
                return Err(LedgerError::new(R::CapacityProtected));
            }
            self.finish_configured_v2_admission(&tx, &v2_finish_row, configured_v2_admission)?;
            self.ensure_terminal_rewrite_headroom(&tx)?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(())
        });
        match result {
            Ok(()) => {
                self.checkpoint_after_committed_history_mutation("reserve_v3");
                Ok(())
            }
            Err(error) => {
                if lease_acquired {
                    if let Err(cleanup_error) =
                        self.release_history_attempt_lease(&row.reservation.identity.attempt_id)
                    {
                        tracing::warn!(
                            target: "bridge_store::sqlite",
                            attempt = row.reservation.identity.attempt_id.as_str(),
                            reason = cleanup_error.reason.as_str(),
                            "failed V3 reservation lease cleanup deferred"
                        );
                    }
                }
                Err(error)
            }
        }
    }

    async fn commit_node_terminal_v2(
        &self,
        id: &bridge_core::ids::AttemptId,
        node: &bridge_core::ids::NodeId,
        terminal_json: &str,
        policy_trigger_json: Option<&str>,
    ) -> Result<
        bridge_core::workflow_history::TerminalWrite,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::execution_policy::{
            ControlEventIdV1, FanOutPolicyNameV1, FanOutPolicyV1, FrozenWorkflowControlsV1,
            NodePrimaryDispositionV1, NodeTerminalV1, PolicyNodeRefV1, PolicyTriggerV1,
        };
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, TerminalWrite,
        };

        let terminal = NodeTerminalV1::decode_canonical(terminal_json.as_bytes())
            .map_err(|_| LedgerError::new(R::Schema))?;
        let trigger = policy_trigger_json
            .map(|encoded| {
                PolicyTriggerV1::decode_canonical(encoded.as_bytes())
                    .map_err(|_| LedgerError::new(R::Schema))
            })
            .transpose()?;
        if terminal.policy_trigger_id.as_ref() != trigger.as_ref().map(|value| &value.id) {
            return Err(LedgerError::new(R::Schema));
        }

        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        let result = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let evidence = load_structured_history_evidence(&tx, id)?
                .ok_or_else(|| LedgerError::new(R::Schema))?;
            let admitted = evidence
                .reservation
                .node(node)
                .ok_or_else(|| LedgerError::new(R::Schema))?;
            let controls: FrozenWorkflowControlsV1 =
                serde_json::from_str(&evidence.reservation.controls_json)
                    .map_err(|_| LedgerError::new(R::Corruption))?;
            if let Some(trigger) = trigger.as_ref() {
                let expected_grace = match controls.fan_out {
                    FanOutPolicyV1::FixedGrace { grace_ms } => Some(grace_ms),
                    FanOutPolicyV1::BoundedIndependent | FanOutPolicyV1::FailFast => None,
                };
                if matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent)
                    || !matches!(
                        terminal.primary,
                        NodePrimaryDispositionV1::Failed | NodePrimaryDispositionV1::TimedOut
                    )
                    || trigger.id != ControlEventIdV1::for_attempt(id, 0)
                    || trigger.node
                        != PolicyNodeRefV1::from_node_id(admitted.sorted_ordinal, node.as_str())
                    || trigger.policy != FanOutPolicyNameV1::from(&controls.fan_out)
                    || trigger.grace_ms != expected_grace
                {
                    return Err(LedgerError::new(R::Schema));
                }
            }
            let mut ticket_keys = vec![ConfiguredV2TicketKey::attempt(
                id,
                crate::history_accounting::MutationKindV2::NodeTerminal,
                admitted.sorted_ordinal,
            )];
            if trigger.is_some() {
                ticket_keys.push(ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::TriggerBarrier,
                    0,
                ));
            }
            let configured_v2_mutation =
                self.begin_configured_v2_mutation(&tx, ticket_keys, wal_reset_proven)?;
            if evidence
                .policy_trigger_json
                .as_deref()
                .is_some_and(|persisted| {
                    policy_trigger_json.is_some_and(|value| value != persisted)
                })
            {
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(TerminalWrite::Conflict);
            }

            let persisted: Option<(String, i64)> = tx
                .query_row(
                    "SELECT terminal_json, terminal_reserve
                 FROM workflow_attempt_node_terminals
                 WHERE attempt_id=?1 AND node_id=?2",
                    rusqlite::params![id.as_str(), node.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((persisted_terminal, terminal_reserve)) = persisted else {
                return Err(LedgerError::new(R::Corruption));
            };
            if terminal_reserve
                != i64::try_from(bridge_core::execution_policy::MAX_NODE_TERMINAL_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Corruption))?
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let placeholder = bridge_core::workflow_history::node_terminal_placeholder_v1();
            if persisted_terminal != placeholder {
                let write = if persisted_terminal == terminal_json
                    && policy_trigger_json
                        .is_none_or(|value| evidence.policy_trigger_json.as_deref() == Some(value))
                {
                    TerminalWrite::Replayed
                } else {
                    TerminalWrite::Conflict
                };
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(write);
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            if !self.history_growth_fits(&tx, 0)? {
                return Err(LedgerError::new(R::CapacityProtected));
            }
            if let Some(trigger_json) = policy_trigger_json {
                let changed = tx
                    .execute(
                        "UPDATE workflow_attempt_summaries
                     SET policy_trigger_json=?2
                     WHERE attempt_id=?1 AND status='active'
                       AND evidence_schema_version=1
                       AND (policy_trigger_json IS NULL OR policy_trigger_json=?2)",
                        rusqlite::params![id.as_str(), trigger_json],
                    )
                    .map_err(|error| history_error(&error))?;
                if changed != 1 {
                    return Ok(TerminalWrite::Conflict);
                }
            }
            let changed = tx
                .execute(
                    "UPDATE workflow_attempt_node_terminals
                 SET terminal_json=?3
                 WHERE attempt_id=?1 AND node_id=?2 AND terminal_json=?4
                   AND terminal_reserve=2048",
                    rusqlite::params![id.as_str(), node.as_str(), terminal_json, placeholder],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Ok(TerminalWrite::Conflict);
            }
            self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(TerminalWrite::Applied)
        })?;
        self.checkpoint_after_committed_history_mutation("commit_node_terminal_v2");
        Ok(result)
    }

    async fn structured_evidence_v2(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<
        Option<bridge_core::workflow_history::AttemptStructuredEvidenceV1>,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        load_structured_history_evidence(&conn, id)
    }

    async fn commit_node_primary_v3(
        &self,
        id: &bridge_core::ids::AttemptId,
        node: &bridge_core::ids::NodeId,
        primary_json: &str,
    ) -> Result<
        bridge_core::workflow_history::TerminalWrite,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, TerminalWrite,
        };
        bridge_core::execution_policy::NodePrimaryRecordV3::decode_canonical(
            primary_json.as_bytes(),
        )
        .map_err(|_| LedgerError::new(R::Schema))?;
        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        let result = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let evidence = load_structured_history_evidence_v3(&tx, id)?
                .ok_or_else(|| LedgerError::new(R::Schema))?;
            let admitted = evidence
                .reservation
                .node(node)
                .ok_or_else(|| LedgerError::new(R::Schema))?;
            let configured_v2_mutation = self.begin_configured_v2_mutation(
                &tx,
                vec![ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::NodeTerminal,
                    admitted.sorted_ordinal,
                )],
                wal_reset_proven,
            )?;
            let persisted: Option<(String, i64)> = tx
                .query_row(
                    "SELECT primary_json, primary_reserve
                     FROM workflow_attempt_node_primaries_v3
                     WHERE attempt_id=?1 AND node_id=?2",
                    rusqlite::params![id.as_str(), node.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((persisted_primary, primary_reserve)) = persisted else {
                return Err(LedgerError::new(R::Corruption));
            };
            if primary_reserve
                != i64::try_from(bridge_core::execution_policy::MAX_NODE_PRIMARY_RECORD_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Corruption))?
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let placeholder = bridge_core::workflow_history::node_primary_placeholder_v3();
            if persisted_primary != placeholder {
                let write = if persisted_primary == primary_json {
                    TerminalWrite::Replayed
                } else {
                    TerminalWrite::Conflict
                };
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(write);
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let changed = tx
                .execute(
                    "UPDATE workflow_attempt_node_primaries_v3
                     SET primary_json=?3
                     WHERE attempt_id=?1 AND node_id=?2 AND primary_json=?4
                       AND primary_reserve=1536",
                    rusqlite::params![id.as_str(), node.as_str(), primary_json, placeholder],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Ok(TerminalWrite::Conflict);
            }
            self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(TerminalWrite::Applied)
        })?;
        self.checkpoint_after_committed_history_mutation("commit_node_primary_v3");
        Ok(result)
    }

    async fn settle_node_cleanup_v3(
        &self,
        id: &bridge_core::ids::AttemptId,
        node: &bridge_core::ids::NodeId,
        cleanup_json: &str,
    ) -> Result<
        bridge_core::workflow_history::TerminalWrite,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, TerminalWrite,
        };
        let cleanup = bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
            cleanup_json.as_bytes(),
        )
        .map_err(|_| LedgerError::new(R::Schema))?;
        if cleanup.cleanup.is_pending() {
            return Err(LedgerError::new(R::Schema));
        }
        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        let result = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let evidence = load_structured_history_evidence_v3(&tx, id)?
                .ok_or_else(|| LedgerError::new(R::Schema))?;
            let admitted = evidence
                .reservation
                .node(node)
                .ok_or_else(|| LedgerError::new(R::Schema))?;
            cleanup
                .validate_for_attempt(id, &admitted.resource_flight_id)
                .map_err(|_| LedgerError::new(R::Schema))?;
            let configured_v2_mutation = self.begin_configured_v2_mutation(
                &tx,
                vec![ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::CleanupSettlement,
                    admitted.sorted_ordinal,
                )],
                wal_reset_proven,
            )?;
            let persisted: Option<(String, i64)> = tx
                .query_row(
                    "SELECT cleanup_json, cleanup_reserve
                     FROM workflow_attempt_node_cleanups_v2
                     WHERE attempt_id=?1 AND node_id=?2",
                    rusqlite::params![id.as_str(), node.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((persisted_cleanup_json, cleanup_reserve)) = persisted else {
                return Err(LedgerError::new(R::Corruption));
            };
            if cleanup_reserve
                != i64::try_from(bridge_core::execution_policy::MAX_NODE_CLEANUP_RECORD_JSON_BYTES)
                    .map_err(|_| LedgerError::new(R::Corruption))?
            {
                return Err(LedgerError::new(R::Corruption));
            }
            if persisted_cleanup_json == cleanup_json {
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(TerminalWrite::Replayed);
            }
            let persisted_cleanup =
                bridge_core::execution_policy::NodeCleanupRecordV2::decode_canonical(
                    persisted_cleanup_json.as_bytes(),
                )
                .map_err(|_| LedgerError::new(R::Corruption))?;
            if !persisted_cleanup.cleanup.is_pending() {
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(TerminalWrite::Conflict);
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let changed = tx
                .execute(
                    "UPDATE workflow_attempt_node_cleanups_v2
                     SET cleanup_json=?3
                     WHERE attempt_id=?1 AND node_id=?2 AND cleanup_json=?4
                       AND cleanup_reserve=2048",
                    rusqlite::params![
                        id.as_str(),
                        node.as_str(),
                        cleanup_json,
                        persisted_cleanup_json
                    ],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Ok(TerminalWrite::Conflict);
            }
            self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(TerminalWrite::Applied)
        })?;
        self.checkpoint_after_committed_history_mutation("settle_node_cleanup_v3");
        Ok(result)
    }

    async fn structured_evidence_v3(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<
        Option<bridge_core::workflow_history::AttemptStructuredEvidenceV3>,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        load_structured_history_evidence_v3(&conn, id)
    }

    async fn mark_prompt_acceptance(
        &self,
        id: &bridge_core::ids::AttemptId,
        acceptance: &str,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        if acceptance != "not_dispatched" && acceptance != "dispatch_uncertain" {
            return Err(LedgerError::new(R::Schema));
        }
        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let configured_v2_mutation = self.begin_configured_v2_mutation(
                &tx,
                vec![ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::PromptAcceptance,
                    0,
                )],
                wal_reset_proven,
            )?;
            let persisted: Option<String> = tx
                .query_row(
                    "SELECT prompt_acceptance FROM workflow_attempt_summaries
                 WHERE attempt_id=?1 AND status='active'",
                    rusqlite::params![id.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let persisted = persisted.ok_or_else(|| LedgerError::new(R::Schema))?;
            if persisted == acceptance {
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(());
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let growth = u64::try_from(acceptance.len()).unwrap_or(u64::MAX);
            if !self.history_growth_fits(&tx, growth)? {
                return Err(LedgerError::new(R::CapacityProtected));
            }
            let changed = tx
                .execute(
                    "UPDATE workflow_attempt_summaries
                 SET prompt_acceptance=?2
                 WHERE attempt_id=?1 AND status='active'
                   AND prompt_acceptance IN ('not_dispatched','unknown','dispatch_uncertain')
                   AND (prompt_acceptance=?2 OR ?2='dispatch_uncertain')",
                    rusqlite::params![id.as_str(), acceptance],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Schema));
            }
            self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(())
        })?;
        self.checkpoint_after_committed_history_mutation("mark_prompt_acceptance");
        Ok(())
    }

    async fn terminalize(
        &self,
        id: &bridge_core::ids::AttemptId,
        terminal: &bridge_core::workflow_history::AttemptTerminal,
    ) -> Result<
        bridge_core::workflow_history::TerminalWrite,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{
            AttemptTerminal, LedgerError, LedgerUnavailableReason as R, TerminalWrite,
        };
        terminal.validate()?;
        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        let result = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let configured_v2_mutation = self.begin_configured_v2_mutation(
                &tx,
                vec![ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::AttemptTerminal,
                    0,
                )],
                wal_reset_proven,
            )?;
            if let Some(evidence) = load_structured_history_evidence(&tx, id)? {
                validate_structured_history_coherence(id, &evidence, true)?;
                if structured_history_node_counts(&evidence)? != terminal.node_counts
                    || evidence.policy_trigger_json != terminal.policy_trigger_json
                {
                    return Err(LedgerError::new(R::Schema));
                }
            }
            let existing: Option<(String, Option<String>, String, Option<i64>, i64)> = tx
                .query_row(
                    "SELECT status, terminal_json, prompt_acceptance,
                            length(terminal_reserve), cleanup_pending
                     FROM workflow_attempt_summaries WHERE attempt_id=?1",
                    rusqlite::params![id.as_str()],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    },
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((
                status,
                prior,
                persisted_prompt_acceptance,
                terminal_reserve,
                cleanup_pending,
            )) = existing
            else {
                return Err(LedgerError::new(R::Schema));
            };
            let mut canonical = terminal.clone();
            canonical.prompt_acceptance =
                bridge_core::workflow_history::conservative_prompt_acceptance(
                    &persisted_prompt_acceptance,
                    &terminal.prompt_acceptance,
                )?;
            canonical.validate()?;
            let json =
                serde_json::to_string(&canonical).map_err(|_| LedgerError::new(R::Schema))?;
            let canonical_cleanup_pending = canonical.cleanup_disposition == "pending";
            if status == "terminal" {
                let persisted_terminal = prior
                    .as_deref()
                    .and_then(|value| serde_json::from_str::<AttemptTerminal>(value).ok())
                    .ok_or_else(|| LedgerError::new(R::Corruption))?;
                persisted_terminal
                    .validate()
                    .map_err(|_| LedgerError::new(R::Corruption))?;
                if history_persisted_bool(cleanup_pending)?
                    != (persisted_terminal.cleanup_disposition == "pending")
                {
                    return Err(LedgerError::new(R::Corruption));
                }
                let write = if prior.as_deref() == Some(json.as_str()) {
                    TerminalWrite::Replayed
                } else {
                    TerminalWrite::Conflict
                };
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(write);
            }
            if history_persisted_bool(cleanup_pending)? {
                return Err(LedgerError::new(R::Corruption));
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let terminal_reserve = terminal_reserve
                .map(u64::try_from)
                .transpose()
                .map_err(|_| LedgerError::new(R::Corruption))?
                .unwrap_or(0);
            let terminal_growth = u64::try_from(json.len())
                .unwrap_or(u64::MAX)
                .saturating_sub(terminal_reserve);
            self.ensure_terminal_rewrite_headroom(&tx)?;
            if !self.history_growth_fits(&tx, terminal_growth)? {
                return Err(LedgerError::new(R::CapacityProtected));
            }
            let changed = tx
                .execute(
                    "UPDATE workflow_attempt_summaries SET status='terminal', completed_ms=?2,
                outcome=?3, degraded=?4, producer_terminal=?5, final_message=?6,
                process_liveness=?7, terminal_evidence_capability=?8,
                terminal_evidence_version=?9, terminal_evidence_source=?10,
                terminal_evidence_complete=?11, telemetry_complete=?12,
                prompt_acceptance=?13, terminal_json=?14, cleanup_pending=?15,
                terminal_reserve=NULL
             WHERE attempt_id=?1 AND status='active'",
                    rusqlite::params![
                        id.as_str(),
                        canonical.completed_ms,
                        canonical.outcome,
                        canonical.degraded,
                        canonical.producer_terminal,
                        canonical.final_message,
                        canonical.process_liveness,
                        canonical.terminal_evidence_capability,
                        canonical.terminal_evidence_version,
                        canonical.terminal_evidence_source,
                        canonical.terminal_evidence_complete,
                        canonical.telemetry_complete,
                        canonical.prompt_acceptance,
                        json,
                        canonical_cleanup_pending
                    ],
                )
                .map_err(|error| history_error(&error))?;
            if changed == 1 {
                if configured_v2_mutation.is_some() {
                    let mut retire = vec![
                        ConfiguredV2TicketKey::attempt(
                            id,
                            crate::history_accounting::MutationKindV2::BootReconciliation,
                            0,
                        ),
                        ConfiguredV2TicketKey::attempt(
                            id,
                            crate::history_accounting::MutationKindV2::PromptAcceptance,
                            0,
                        ),
                    ];
                    if !canonical_cleanup_pending {
                        retire.push(ConfiguredV2TicketKey::attempt(
                            id,
                            crate::history_accounting::MutationKindV2::CleanupSettlement,
                            0,
                        ));
                    }
                    let trigger_ticket: Option<i64> = tx
                        .query_row(
                            "SELECT state FROM workflow_history_mutation_reserve
                             WHERE attempt_id=?1 AND mutation_kind=?2 AND ordinal=0",
                            rusqlite::params![
                                id.as_str(),
                                crate::history_accounting::MutationKindV2::TriggerBarrier.code(),
                            ],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(|error| history_error(&error))?;
                    if trigger_ticket.is_some() {
                        retire.push(ConfiguredV2TicketKey::attempt(
                            id,
                            crate::history_accounting::MutationKindV2::TriggerBarrier,
                            0,
                        ));
                    }
                    self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &retire)?;
                } else {
                    self.increment_configured_terminal_rows(&tx)?;
                }
                self.ensure_terminal_rewrite_headroom(&tx)?;
                #[cfg(test)]
                history_mutation_failpoint(
                    self.history_path.as_deref(),
                    id,
                    HistoryMutationFailpointKind::TerminalSqliteFull,
                )?;
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(TerminalWrite::Applied);
            }
            Err(LedgerError::new(R::Io))
        });
        match result {
            Ok(write) => {
                self.checkpoint_after_committed_history_mutation("terminalize");
                if let Err(error) = self.release_history_attempt_lease(id) {
                    tracing::warn!(
                        target: "bridge_store::sqlite",
                        attempt = id.as_str(),
                        reason = error.reason.as_str(),
                        "terminalization committed; stale lease-file cleanup deferred"
                    );
                }
                Ok(write)
            }
            Err(error) => Err(error),
        }
    }

    async fn settle_cleanup(
        &self,
        id: &bridge_core::ids::AttemptId,
        disposition: &str,
    ) -> Result<
        bridge_core::workflow_history::TerminalWrite,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{
            AttemptTerminal, LedgerError, LedgerUnavailableReason as R, TerminalWrite,
        };
        if !matches!(
            disposition,
            "complete" | "retained" | "preserved" | "unknown" | "failed"
        ) {
            return Err(LedgerError::new(R::Schema));
        }
        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        let result = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let configured_v2_mutation = self.begin_configured_v2_mutation(
                &tx,
                vec![ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::CleanupSettlement,
                    0,
                )],
                wal_reset_proven,
            )?;
            let prior: Option<(String, i64)> = tx
                .query_row(
                    "SELECT terminal_json, cleanup_pending FROM workflow_attempt_summaries
                 WHERE attempt_id=?1 AND status='terminal'",
                    rusqlite::params![id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((prior, cleanup_pending)) = prior else {
                return Err(LedgerError::new(R::Schema));
            };
            let cleanup_pending = history_persisted_bool(cleanup_pending)?;
            let mut terminal: AttemptTerminal =
                serde_json::from_str(&prior).map_err(|_| LedgerError::new(R::Corruption))?;
            terminal
                .validate()
                .map_err(|_| LedgerError::new(R::Corruption))?;
            if terminal.cleanup_disposition == disposition {
                if cleanup_pending {
                    return Err(LedgerError::new(R::Corruption));
                }
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(TerminalWrite::Replayed);
            }
            if terminal.cleanup_disposition != "pending" {
                if cleanup_pending {
                    return Err(LedgerError::new(R::Corruption));
                }
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(TerminalWrite::Conflict);
            }
            if !cleanup_pending {
                return Err(LedgerError::new(R::Corruption));
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            terminal.cleanup_disposition = disposition.to_owned();
            terminal.validate()?;
            let updated =
                serde_json::to_string(&terminal).map_err(|_| LedgerError::new(R::Schema))?;
            let growth =
                u64::try_from(updated.len().saturating_sub(prior.len())).unwrap_or(u64::MAX);
            if !self.history_growth_fits(&tx, growth)? {
                return Err(LedgerError::new(R::CapacityProtected));
            }
            let changed = tx
                .execute(
                    "UPDATE workflow_attempt_summaries
                 SET terminal_json=?2, cleanup_pending=0
                 WHERE attempt_id=?1 AND status='terminal' AND terminal_json=?3
                   AND cleanup_pending=1",
                    rusqlite::params![id.as_str(), updated, prior],
                )
                .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Ok(TerminalWrite::Conflict);
            }
            self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(TerminalWrite::Applied)
        })?;
        if result == TerminalWrite::Applied {
            self.checkpoint_after_committed_history_mutation("settle_cleanup");
        }
        Ok(result)
    }

    async fn record_activity_tally(
        &self,
        id: &bridge_core::ids::AttemptId,
        tally: &bridge_core::attempt_activity::ActivityTally,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        let json = serde_json::to_string(tally).map_err(|_| LedgerError::new(R::Schema))?;
        if json.len() > bridge_core::attempt_activity::MAX_ATTACHMENT_ENCODING_BYTES {
            return Err(LedgerError::new(R::Schema));
        }
        let _admission_lease = self.acquire_history_admission_lease()?;
        self.checkpoint_and_verify_history_size()?;
        self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let configured_v2_mutation = self.begin_configured_v2_mutation(
                &tx,
                vec![ConfiguredV2TicketKey::attempt(
                    id,
                    crate::history_accounting::MutationKindV2::FinalActivity,
                    0,
                )],
                wal_reset_proven,
            )?;
            let prior: Option<(Option<String>, i64)> = tx
                .query_row(
                    "SELECT activity_json, activity_overflow
                     FROM workflow_history_attachment WHERE attempt_id=?1",
                    rusqlite::params![id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((prior_json, prior_overflow)) = prior else {
                return Err(LedgerError::new(R::Schema));
            };
            let prior_overflow = history_persisted_bool(prior_overflow)?;
            if prior_json.as_deref() == Some(json.as_str()) && prior_overflow == tally.overflowed {
                tx.commit().map_err(|error| history_error(&error))?;
                return Ok(());
            }
            if configured_v2_mutation
                .as_ref()
                .is_some_and(|mutation| !mutation.all_reserved() || prior_json.is_some())
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let changed = if configured_v2_mutation.is_some() {
                tx.execute(
                    "UPDATE workflow_history_attachment
                     SET activity_json=?2, activity_overflow=?3
                     WHERE attempt_id=?1 AND activity_json IS NULL",
                    rusqlite::params![id.as_str(), json, tally.overflowed],
                )
            } else {
                tx.execute(
                    "UPDATE workflow_history_attachment
                     SET activity_json=?2, activity_overflow=?3 WHERE attempt_id=?1",
                    rusqlite::params![id.as_str(), json, tally.overflowed],
                )
            }
            .map_err(|error| history_error(&error))?;
            if changed != 1 {
                return Err(LedgerError::new(R::Schema));
            }
            self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(())
        })?;
        self.checkpoint_after_committed_history_mutation("record_activity_tally");
        Ok(())
    }

    async fn activity_tally(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<
        Option<bridge_core::attempt_activity::ActivityTally>,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let json: Option<Option<String>> = conn
            .query_row(
                "SELECT activity_json FROM workflow_history_attachment WHERE attempt_id=?1",
                rusqlite::params![id.as_str()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| history_error(&error))?;
        json.flatten()
            .map(|value| serde_json::from_str(&value).map_err(|_| LedgerError::new(R::Corruption)))
            .transpose()
    }

    async fn set_pinned(
        &self,
        id: &bridge_core::ids::AttemptId,
        pinned: bool,
    ) -> Result<bool, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            AttemptReservation, LedgerError, LedgerUnavailableReason as R,
        };

        let _admission_lease = self.acquire_history_admission_lease()?;
        #[cfg(test)]
        history_transaction_pause(
            self.history_path.as_deref(),
            HistoryTransactionPausePoint::SetPinned,
        );
        self.checkpoint_and_verify_history_size()?;
        let changed = self.with_serialized_history_write(|conn, wal_reset_proven| {
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| history_error(&error))?;
            let persisted: Option<(i64, String, Option<String>)> = tx
                .query_row(
                    "SELECT pinned, reservation_json, structured_reservation_json
                 FROM workflow_attempt_summaries WHERE attempt_id=?1",
                    rusqlite::params![id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(|error| history_error(&error))?;
            let Some((persisted_pinned, reservation_json, structured_reservation_json)) = persisted
            else {
                return Err(LedgerError::new(R::Schema));
            };
            let mut reservation: AttemptReservation = serde_json::from_str(&reservation_json)
                .map_err(|_| LedgerError::new(R::Corruption))?;
            if reservation.identity.attempt_id != *id
                || !matches!(persisted_pinned, 0 | 1)
                || (persisted_pinned == 1) != reservation.pinned
            {
                return Err(LedgerError::new(R::Corruption));
            }
            let changed = reservation.pinned != pinned;
            if changed {
                let configured_v2_mutation = self.begin_configured_v2_dynamic_mutation(
                    &tx,
                    crate::history_accounting::MutationKindV2::PinChange,
                    wal_reset_proven,
                )?;
                reservation.pinned = pinned;
                reservation.validate()?;
                let updated_reservation_json =
                    serde_json::to_string(&reservation).map_err(|_| LedgerError::new(R::Schema))?;
                let updated_structured_json = structured_reservation_json
                    .as_deref()
                    .map(|encoded| {
                        let mut structured: bridge_core::workflow_history::AttemptReservationV2 =
                            serde_json::from_str(encoded)
                                .map_err(|_| LedgerError::new(R::Corruption))?;
                        if structured.reservation.identity.attempt_id != *id {
                            return Err(LedgerError::new(R::Corruption));
                        }
                        structured.reservation.pinned = pinned;
                        structured.validate()?;
                        serde_json::to_string(&structured).map_err(|_| LedgerError::new(R::Schema))
                    })
                    .transpose()?;
                let growth = u64::try_from(
                    updated_reservation_json
                        .len()
                        .saturating_sub(reservation_json.len())
                        .saturating_add(
                            updated_structured_json
                                .as_ref()
                                .zip(structured_reservation_json.as_ref())
                                .map_or(0, |(updated, prior)| {
                                    updated.len().saturating_sub(prior.len())
                                }),
                        ),
                )
                .unwrap_or(u64::MAX);
                if !self.history_growth_fits(&tx, growth)? {
                    return Err(LedgerError::new(R::CapacityProtected));
                }
                let updated = tx
                    .execute(
                        "UPDATE workflow_attempt_summaries
                     SET pinned=?2, reservation_json=?3, structured_reservation_json=?4
                     WHERE attempt_id=?1",
                        rusqlite::params![
                            id.as_str(),
                            pinned,
                            updated_reservation_json,
                            updated_structured_json.as_deref()
                        ],
                    )
                    .map_err(|error| history_error(&error))?;
                if updated != 1 {
                    return Err(LedgerError::new(R::Io));
                }
                self.finish_configured_v2_mutation(&tx, configured_v2_mutation, &[])?;
            }
            tx.commit().map_err(|error| history_error(&error))?;
            Ok(changed)
        })?;
        self.checkpoint_after_committed_history_mutation("set_pinned");
        Ok(changed)
    }

    async fn interrupt_active(
        &self,
        completed_ms: i64,
    ) -> Result<u64, bridge_core::workflow_history::LedgerError> {
        self.interrupt_active_sync(completed_ms, &[])
    }

    async fn interrupt_active_excluding(
        &self,
        completed_ms: i64,
        excluded: &[bridge_core::ids::AttemptId],
    ) -> Result<u64, bridge_core::workflow_history::LedgerError> {
        self.interrupt_active_sync(completed_ms, excluded)
    }

    async fn latest_reservation_for_task(
        &self,
        task: &bridge_core::ids::TaskId,
    ) -> Result<
        Option<bridge_core::workflow_history::AttemptReservation>,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        struct PersistedLatestReservation {
            attempt_id: String,
            execution_id: String,
            parent_attempt_id: Option<String>,
            ordinal: i64,
            task_id: Option<String>,
            workflow: String,
            task_class: String,
            surface: String,
            policy: String,
            workload_fingerprint: String,
            workload_fingerprint_complete: i64,
            started_ms: i64,
            pinned: i64,
            reservation_json: String,
            authority_attempt_id: Option<String>,
            authority_execution_id: Option<String>,
            authority_ordinal: Option<i64>,
            authority_task_id: Option<String>,
            authority_surface: Option<String>,
            authority_history_disposition: Option<i64>,
        }

        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let disposition_projection = match history_identity_disposition_column(&conn)
            .map_err(|error| schema_migration_error(&error))?
        {
            HistoryIdentityDispositionColumn::LegacySummaryAttached => "authority.summary_attached",
            HistoryIdentityDispositionColumn::HistoryDisposition => "authority.history_disposition",
        };
        let query = format!(
            "SELECT summary.attempt_id, summary.execution_id,
                    summary.parent_attempt_id, summary.ordinal, summary.task_id,
                    summary.workflow, summary.task_class, summary.surface, summary.policy,
                    summary.workload_fingerprint, summary.workload_fingerprint_complete,
                    summary.started_ms, summary.pinned, summary.reservation_json,
                    authority.attempt_id, authority.execution_id, authority.ordinal,
                    authority.task_id, authority.owner_surface, {disposition_projection}
             FROM workflow_attempt_summaries summary
             LEFT JOIN attempt_identities authority
               ON authority.attempt_id=summary.attempt_id
             WHERE summary.task_id=?1
             ORDER BY summary.ordinal DESC, summary.started_ms DESC LIMIT 1"
        );
        let row: Option<PersistedLatestReservation> = conn
            .query_row(&query, rusqlite::params![task.as_str()], |row| {
                Ok(PersistedLatestReservation {
                    attempt_id: row.get(0)?,
                    execution_id: row.get(1)?,
                    parent_attempt_id: row.get(2)?,
                    ordinal: row.get(3)?,
                    task_id: row.get(4)?,
                    workflow: row.get(5)?,
                    task_class: row.get(6)?,
                    surface: row.get(7)?,
                    policy: row.get(8)?,
                    workload_fingerprint: row.get(9)?,
                    workload_fingerprint_complete: row.get(10)?,
                    started_ms: row.get(11)?,
                    pinned: row.get(12)?,
                    reservation_json: row.get(13)?,
                    authority_attempt_id: row.get(14)?,
                    authority_execution_id: row.get(15)?,
                    authority_ordinal: row.get(16)?,
                    authority_task_id: row.get(17)?,
                    authority_surface: row.get(18)?,
                    authority_history_disposition: row.get(19)?,
                })
            })
            .optional()
            .map_err(|error| history_attempt_read_error(&error))?;
        row.map(|row| {
            validate_persisted_reservation(
                PersistedReservationProjection {
                    attempt_id: &row.attempt_id,
                    execution_id: &row.execution_id,
                    parent_attempt_id: row.parent_attempt_id.as_deref(),
                    ordinal: row.ordinal,
                    task_id: row.task_id.as_deref(),
                    workflow: &row.workflow,
                    task_class: &row.task_class,
                    surface: &row.surface,
                    policy: &row.policy,
                    workload_fingerprint: &row.workload_fingerprint,
                    workload_fingerprint_complete: row.workload_fingerprint_complete,
                    started_ms: row.started_ms,
                    pinned: row.pinned,
                    reservation_json: &row.reservation_json,
                    authority_attempt_id: row.authority_attempt_id.as_deref(),
                    authority_execution_id: row.authority_execution_id.as_deref(),
                    authority_ordinal: row.authority_ordinal,
                    authority_task_id: row.authority_task_id.as_deref(),
                    authority_surface: row.authority_surface.as_deref(),
                    authority_history_disposition: row.authority_history_disposition,
                },
                None,
                Some(task),
            )
        })
        .transpose()
    }

    async fn attempt(
        &self,
        id: &bridge_core::ids::AttemptId,
    ) -> Result<
        Option<bridge_core::workflow_history::AttemptRecord>,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{
            AttemptRecord, AttemptTerminal, LedgerError, LedgerUnavailableReason as R,
        };

        struct PersistedAttempt {
            attempt_id: String,
            execution_id: String,
            parent_attempt_id: Option<String>,
            ordinal: i64,
            task_id: Option<String>,
            workflow: String,
            task_class: String,
            surface: String,
            policy: String,
            workload_fingerprint: String,
            workload_fingerprint_complete: i64,
            started_ms: i64,
            completed_ms: Option<i64>,
            status: String,
            prompt_acceptance: String,
            producer_terminal: String,
            final_message: String,
            process_liveness: String,
            terminal_evidence_capability: String,
            terminal_evidence_version: String,
            terminal_evidence_source: String,
            terminal_evidence_complete: i64,
            telemetry_complete: i64,
            outcome: Option<String>,
            degraded: i64,
            pinned: i64,
            cleanup_pending: i64,
            reservation_json: String,
            terminal_json: Option<String>,
            authority_attempt_id: Option<String>,
            authority_execution_id: Option<String>,
            authority_ordinal: Option<i64>,
            authority_task_id: Option<String>,
            authority_surface: Option<String>,
            authority_history_disposition: Option<i64>,
        }

        let corruption = || LedgerError::new(R::Corruption);
        let persisted_bool = history_persisted_bool;
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let disposition_projection = match history_identity_disposition_column(&conn)
            .map_err(|error| schema_migration_error(&error))?
        {
            HistoryIdentityDispositionColumn::LegacySummaryAttached => "authority.summary_attached",
            HistoryIdentityDispositionColumn::HistoryDisposition => "authority.history_disposition",
        };
        let query = format!(
            "SELECT summary.attempt_id, summary.execution_id,
                    summary.parent_attempt_id, summary.ordinal, summary.task_id,
                    summary.workflow, summary.task_class, summary.surface, summary.policy,
                    summary.workload_fingerprint, summary.workload_fingerprint_complete,
                    summary.started_ms, summary.completed_ms, summary.status,
                    summary.prompt_acceptance, summary.producer_terminal,
                    summary.final_message, summary.process_liveness,
                    summary.terminal_evidence_capability,
                    summary.terminal_evidence_version, summary.terminal_evidence_source,
                    summary.terminal_evidence_complete, summary.telemetry_complete,
                    summary.outcome, summary.degraded, summary.pinned,
                    summary.cleanup_pending,
                    summary.reservation_json, summary.terminal_json,
                    authority.attempt_id, authority.execution_id, authority.ordinal,
                    authority.task_id, authority.owner_surface, {disposition_projection}
             FROM workflow_attempt_summaries summary
             LEFT JOIN attempt_identities authority
               ON authority.attempt_id=summary.attempt_id
             WHERE summary.attempt_id=?1"
        );
        let row: Option<PersistedAttempt> = conn
            .query_row(&query, rusqlite::params![id.as_str()], |row| {
                Ok(PersistedAttempt {
                    attempt_id: row.get(0)?,
                    execution_id: row.get(1)?,
                    parent_attempt_id: row.get(2)?,
                    ordinal: row.get(3)?,
                    task_id: row.get(4)?,
                    workflow: row.get(5)?,
                    task_class: row.get(6)?,
                    surface: row.get(7)?,
                    policy: row.get(8)?,
                    workload_fingerprint: row.get(9)?,
                    workload_fingerprint_complete: row.get(10)?,
                    started_ms: row.get(11)?,
                    completed_ms: row.get(12)?,
                    status: row.get(13)?,
                    prompt_acceptance: row.get(14)?,
                    producer_terminal: row.get(15)?,
                    final_message: row.get(16)?,
                    process_liveness: row.get(17)?,
                    terminal_evidence_capability: row.get(18)?,
                    terminal_evidence_version: row.get(19)?,
                    terminal_evidence_source: row.get(20)?,
                    terminal_evidence_complete: row.get(21)?,
                    telemetry_complete: row.get(22)?,
                    outcome: row.get(23)?,
                    degraded: row.get(24)?,
                    pinned: row.get(25)?,
                    cleanup_pending: row.get(26)?,
                    reservation_json: row.get(27)?,
                    terminal_json: row.get(28)?,
                    authority_attempt_id: row.get(29)?,
                    authority_execution_id: row.get(30)?,
                    authority_ordinal: row.get(31)?,
                    authority_task_id: row.get(32)?,
                    authority_surface: row.get(33)?,
                    authority_history_disposition: row.get(34)?,
                })
            })
            .optional()
            .map_err(|error| history_attempt_read_error(&error))?;
        row.map(|row| {
            let projected_pinned = persisted_bool(row.pinned)?;
            let projected_cleanup_pending = persisted_bool(row.cleanup_pending)?;
            let mut reservation = validate_persisted_reservation(
                PersistedReservationProjection {
                    attempt_id: &row.attempt_id,
                    execution_id: &row.execution_id,
                    parent_attempt_id: row.parent_attempt_id.as_deref(),
                    ordinal: row.ordinal,
                    task_id: row.task_id.as_deref(),
                    workflow: &row.workflow,
                    task_class: &row.task_class,
                    surface: &row.surface,
                    policy: &row.policy,
                    workload_fingerprint: &row.workload_fingerprint,
                    workload_fingerprint_complete: row.workload_fingerprint_complete,
                    started_ms: row.started_ms,
                    pinned: row.pinned,
                    reservation_json: &row.reservation_json,
                    authority_attempt_id: row.authority_attempt_id.as_deref(),
                    authority_execution_id: row.authority_execution_id.as_deref(),
                    authority_ordinal: row.authority_ordinal,
                    authority_task_id: row.authority_task_id.as_deref(),
                    authority_surface: row.authority_surface.as_deref(),
                    authority_history_disposition: row.authority_history_disposition,
                },
                Some(id),
                None,
            )?;

            if !matches!(
                row.prompt_acceptance.as_str(),
                "not_dispatched" | "dispatch_uncertain" | "unknown"
            ) {
                return Err(corruption());
            }
            let projected_prompt_acceptance =
                bridge_core::workflow_history::conservative_prompt_acceptance(
                    &reservation.prompt_acceptance,
                    &row.prompt_acceptance,
                )
                .map_err(|_| corruption())?;
            if projected_prompt_acceptance != row.prompt_acceptance {
                return Err(corruption());
            }
            if row.status == "active"
                && reservation.prompt_acceptance != row.prompt_acceptance
                && row.prompt_acceptance != "dispatch_uncertain"
            {
                return Err(corruption());
            }
            let terminal = row
                .terminal_json
                .as_deref()
                .map(|value| {
                    serde_json::from_str::<AttemptTerminal>(value).map_err(|_| corruption())
                })
                .transpose()?;
            let legacy_conservative_prompt_projection = matches!(
                (row.status.as_str(), terminal.as_ref()),
                ("terminal", Some(terminal))
                    if row.prompt_acceptance == "not_dispatched"
                        && terminal.prompt_acceptance == "unknown"
                        && terminal.terminal_reason == "prompt_barrier_failed"
                        && matches!(terminal.outcome.as_str(), "failed" | "interrupted")
                        && terminal.producer_terminal == "unknown"
                        && terminal.final_message == "unknown"
                        && terminal.process_liveness == "unknown"
                        && terminal.terminal_evidence_capability == "unsupported"
                        && terminal.terminal_evidence_version == "none"
                        && terminal.terminal_evidence_source == "none"
                        && !terminal.terminal_evidence_complete
                        && terminal.degraded
                        && !terminal.telemetry_complete
            );
            // Prompt state may advance conservatively from the immutable
            // reservation snapshot, but the projected column may never erase
            // evidence from it. The one legacy seed shape above predates the
            // projected prompt-column update after a failed dispatch barrier;
            // exact reads conservatively expose its immutable terminal value.
            reservation.prompt_acceptance = if legacy_conservative_prompt_projection {
                "unknown".to_owned()
            } else {
                row.prompt_acceptance.clone()
            };
            reservation.pinned = projected_pinned;
            reservation.validate().map_err(|_| corruption())?;
            match (row.status.as_str(), terminal.as_ref()) {
                ("active", None) => {
                    if projected_cleanup_pending
                        || row.completed_ms.is_some()
                        || row.outcome.is_some()
                        || row.producer_terminal != "unknown"
                        || row.final_message != "unknown"
                        || row.process_liveness != "unknown"
                        || row.terminal_evidence_capability != "unsupported"
                        || row.terminal_evidence_version != "none"
                        || row.terminal_evidence_source != "none"
                        || persisted_bool(row.terminal_evidence_complete)?
                        || persisted_bool(row.telemetry_complete)?
                        || persisted_bool(row.degraded)?
                    {
                        return Err(corruption());
                    }
                }
                ("terminal", Some(terminal)) => {
                    terminal.validate().map_err(|_| corruption())?;
                    if projected_cleanup_pending != (terminal.cleanup_disposition == "pending")
                        || row.completed_ms != Some(terminal.completed_ms)
                        || row.outcome.as_deref() != Some(terminal.outcome.as_str())
                        || persisted_bool(row.degraded)? != terminal.degraded
                        || row.producer_terminal != terminal.producer_terminal
                        || row.final_message != terminal.final_message
                        || row.process_liveness != terminal.process_liveness
                        || row.terminal_evidence_capability != terminal.terminal_evidence_capability
                        || row.terminal_evidence_version != terminal.terminal_evidence_version
                        || row.terminal_evidence_source != terminal.terminal_evidence_source
                        || persisted_bool(row.terminal_evidence_complete)?
                            != terminal.terminal_evidence_complete
                        || persisted_bool(row.telemetry_complete)? != terminal.telemetry_complete
                        || (row.prompt_acceptance != terminal.prompt_acceptance
                            && !legacy_conservative_prompt_projection)
                    {
                        return Err(corruption());
                    }
                }
                _ => return Err(corruption()),
            }
            let terminal = terminal.map(|terminal| {
                bridge_core::workflow_history::compatibility_project_terminal(
                    reservation.surface,
                    &terminal,
                )
                .into_owned()
            });

            Ok(AttemptRecord {
                reservation,
                terminal,
            })
        })
        .transpose()
    }

    async fn completed_between(
        &self,
        start_ms: i64,
        end_ms: i64,
    ) -> Result<
        Vec<bridge_core::workflow_history::CompletedAttempt>,
        bridge_core::workflow_history::LedgerError,
    > {
        use bridge_core::workflow_history::{
            CompletedAttempt, LedgerError, LedgerUnavailableReason as R,
        };
        if start_ms < 0 || end_ms < start_ms {
            return Err(LedgerError::new(R::Schema));
        }
        struct PersistedCompleted {
            attempt_id: String,
            execution_id: String,
            parent_attempt_id: Option<String>,
            ordinal: i64,
            task_id: Option<String>,
            workflow: String,
            task_class: String,
            surface: String,
            policy: String,
            workload_fingerprint: String,
            workload_fingerprint_complete: i64,
            started_ms: i64,
            pinned: i64,
            cleanup_pending: i64,
            reservation_json: String,
            terminal_json: String,
            completed_ms: i64,
            outcome: String,
            degraded: i64,
            prompt_acceptance: String,
            producer_terminal: String,
            final_message: String,
            process_liveness: String,
            terminal_evidence_capability: String,
            terminal_evidence_version: String,
            terminal_evidence_source: String,
            terminal_evidence_complete: i64,
            telemetry_complete: i64,
            authority_attempt_id: Option<String>,
            authority_execution_id: Option<String>,
            authority_ordinal: Option<i64>,
            authority_task_id: Option<String>,
            authority_surface: Option<String>,
            authority_history_disposition: Option<i64>,
        }

        let corruption = || LedgerError::new(R::Corruption);
        let persisted_bool = |value| -> Result<bool, LedgerError> {
            match value {
                0 => Ok(false),
                1 => Ok(true),
                _ => Err(corruption()),
            }
        };
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let disposition_projection = match history_identity_disposition_column(&conn)
            .map_err(|error| schema_migration_error(&error))?
        {
            HistoryIdentityDispositionColumn::LegacySummaryAttached => "authority.summary_attached",
            HistoryIdentityDispositionColumn::HistoryDisposition => "authority.history_disposition",
        };
        // Keep this statement and its rows alive through validation and
        // compatibility projection so retention cannot split selection from
        // decoding across SQLite snapshots.
        let query = format!(
            "SELECT summary.attempt_id, summary.execution_id,
                    summary.parent_attempt_id, summary.ordinal, summary.task_id,
                    summary.workflow, summary.task_class, summary.surface, summary.policy,
                    summary.workload_fingerprint, summary.workload_fingerprint_complete,
                    summary.started_ms, summary.pinned, summary.cleanup_pending,
                    summary.reservation_json, summary.terminal_json,
                    summary.completed_ms, summary.outcome,
                    summary.degraded, summary.prompt_acceptance, summary.producer_terminal,
                    summary.final_message, summary.process_liveness,
                    summary.terminal_evidence_capability,
                    summary.terminal_evidence_version, summary.terminal_evidence_source,
                    summary.terminal_evidence_complete, summary.telemetry_complete,
                    authority.attempt_id, authority.execution_id, authority.ordinal,
                    authority.task_id, authority.owner_surface, {disposition_projection}
             FROM workflow_attempt_summaries summary
             LEFT JOIN attempt_identities authority
               ON authority.attempt_id=summary.attempt_id
             WHERE summary.status='terminal'
               AND summary.completed_ms>=?1 AND summary.completed_ms<=?2
             ORDER BY summary.completed_ms, summary.attempt_id"
        );
        let mut stmt = conn
            .prepare(&query)
            .map_err(|error| history_migration_error(&error))?;
        let rows = stmt
            .query_map(rusqlite::params![start_ms, end_ms], |row| {
                Ok(PersistedCompleted {
                    attempt_id: row.get(0)?,
                    execution_id: row.get(1)?,
                    parent_attempt_id: row.get(2)?,
                    ordinal: row.get(3)?,
                    task_id: row.get(4)?,
                    workflow: row.get(5)?,
                    task_class: row.get(6)?,
                    surface: row.get(7)?,
                    policy: row.get(8)?,
                    workload_fingerprint: row.get(9)?,
                    workload_fingerprint_complete: row.get(10)?,
                    started_ms: row.get(11)?,
                    pinned: row.get(12)?,
                    cleanup_pending: row.get(13)?,
                    reservation_json: row.get(14)?,
                    terminal_json: row.get(15)?,
                    completed_ms: row.get(16)?,
                    outcome: row.get(17)?,
                    degraded: row.get(18)?,
                    prompt_acceptance: row.get(19)?,
                    producer_terminal: row.get(20)?,
                    final_message: row.get(21)?,
                    process_liveness: row.get(22)?,
                    terminal_evidence_capability: row.get(23)?,
                    terminal_evidence_version: row.get(24)?,
                    terminal_evidence_source: row.get(25)?,
                    terminal_evidence_complete: row.get(26)?,
                    telemetry_complete: row.get(27)?,
                    authority_attempt_id: row.get(28)?,
                    authority_execution_id: row.get(29)?,
                    authority_ordinal: row.get(30)?,
                    authority_task_id: row.get(31)?,
                    authority_surface: row.get(32)?,
                    authority_history_disposition: row.get(33)?,
                })
            })
            .map_err(|error| history_migration_error(&error))?;

        let mut out = Vec::new();
        for row in rows {
            let row = row.map_err(|error| history_attempt_read_error(&error))?;
            let mut reservation = validate_persisted_reservation(
                PersistedReservationProjection {
                    attempt_id: &row.attempt_id,
                    execution_id: &row.execution_id,
                    parent_attempt_id: row.parent_attempt_id.as_deref(),
                    ordinal: row.ordinal,
                    task_id: row.task_id.as_deref(),
                    workflow: &row.workflow,
                    task_class: &row.task_class,
                    surface: &row.surface,
                    policy: &row.policy,
                    workload_fingerprint: &row.workload_fingerprint,
                    workload_fingerprint_complete: row.workload_fingerprint_complete,
                    started_ms: row.started_ms,
                    pinned: row.pinned,
                    reservation_json: &row.reservation_json,
                    authority_attempt_id: row.authority_attempt_id.as_deref(),
                    authority_execution_id: row.authority_execution_id.as_deref(),
                    authority_ordinal: row.authority_ordinal,
                    authority_task_id: row.authority_task_id.as_deref(),
                    authority_surface: row.authority_surface.as_deref(),
                    authority_history_disposition: row.authority_history_disposition,
                },
                None,
                None,
            )?;
            let projected_prompt_acceptance =
                bridge_core::workflow_history::conservative_prompt_acceptance(
                    &reservation.prompt_acceptance,
                    &row.prompt_acceptance,
                )
                .map_err(|_| corruption())?;
            if projected_prompt_acceptance != row.prompt_acceptance {
                return Err(corruption());
            }

            let terminal = serde_json::from_str::<bridge_core::workflow_history::AttemptTerminal>(
                &row.terminal_json,
            )
            .map_err(|_| corruption())?;
            terminal.validate().map_err(|_| corruption())?;
            if persisted_bool(row.cleanup_pending)? != (terminal.cleanup_disposition == "pending") {
                return Err(corruption());
            }

            let legacy_conservative_prompt_projection = row.prompt_acceptance == "not_dispatched"
                && terminal.prompt_acceptance == "unknown"
                && terminal.terminal_reason == "prompt_barrier_failed"
                && matches!(terminal.outcome.as_str(), "failed" | "interrupted")
                && terminal.producer_terminal == "unknown"
                && terminal.final_message == "unknown"
                && terminal.process_liveness == "unknown"
                && terminal.terminal_evidence_capability == "unsupported"
                && terminal.terminal_evidence_version == "none"
                && terminal.terminal_evidence_source == "none"
                && !terminal.terminal_evidence_complete
                && terminal.degraded
                && !terminal.telemetry_complete;
            if row.surface != reservation.surface.as_str()
                || row.completed_ms != terminal.completed_ms
                || row.outcome != terminal.outcome
                || persisted_bool(row.degraded)? != terminal.degraded
                || row.producer_terminal != terminal.producer_terminal
                || row.final_message != terminal.final_message
                || row.process_liveness != terminal.process_liveness
                || row.terminal_evidence_capability != terminal.terminal_evidence_capability
                || row.terminal_evidence_version != terminal.terminal_evidence_version
                || row.terminal_evidence_source != terminal.terminal_evidence_source
                || persisted_bool(row.terminal_evidence_complete)?
                    != terminal.terminal_evidence_complete
                || persisted_bool(row.telemetry_complete)? != terminal.telemetry_complete
                || (row.prompt_acceptance != terminal.prompt_acceptance
                    && !legacy_conservative_prompt_projection)
            {
                return Err(corruption());
            }
            reservation.prompt_acceptance = if legacy_conservative_prompt_projection {
                "unknown".to_owned()
            } else {
                row.prompt_acceptance
            };
            reservation.validate().map_err(|_| corruption())?;

            let completed = CompletedAttempt {
                reservation,
                terminal,
            };
            out.push(
                bridge_core::workflow_history::compatibility_project_completed(&completed)
                    .into_owned(),
            );
        }
        Ok(out)
    }
}

/// Purely select the owner-private history path used when no configured store exists.
pub fn select_platform_history(
) -> Result<PlatformHistorySelection, bridge_core::workflow_history::LedgerError> {
    Ok(PlatformHistorySelection {
        path: bridge_core::platform_state::platform_state_dir()?.join("workflow-history.sqlite"),
    })
}

/// Compatibility/read-only path API. Selection alone never bootstraps.
pub fn platform_history_path(
) -> Result<std::path::PathBuf, bridge_core::workflow_history::LedgerError> {
    select_platform_history().map(|selection| selection.path)
}

pub(super) fn preflight_platform_history_physical_limit(
    path: &std::path::Path,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{
        LedgerError, LedgerUnavailableReason as R, MAX_CHARGED_BYTES,
    };

    fn regular_file_len(
        path: &std::path::Path,
    ) -> Result<u64, bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

        match std::fs::symlink_metadata(path) {
            Ok(metadata) => {
                if !metadata.file_type().is_file() {
                    return Err(LedgerError::new(R::Open));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if metadata.nlink() != 1 {
                        return Err(LedgerError::new(R::Open));
                    }
                }
                Ok(metadata.len())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(history_io_error_with_permission(
                &error,
                R::Io,
                R::Permission,
            )),
        }
    }

    let main_bytes = regular_file_len(path)?;
    let mut aggregate_bytes = main_bytes;
    for suffix in ["-wal", "-journal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        aggregate_bytes =
            aggregate_bytes.saturating_add(regular_file_len(std::path::Path::new(&sidecar))?);
    }
    let main_budget = MAX_CHARGED_BYTES
        .checked_sub(HISTORY_SIDECAR_HEADROOM_BYTES)
        .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
    if main_bytes > main_budget
        || aggregate_bytes.saturating_add(HISTORY_DISK_TRANSACTION_HEADROOM_BYTES)
            > MAX_CHARGED_BYTES
    {
        return Err(LedgerError::new(R::CapacityProtected));
    }
    if main_bytes == 0 {
        return Ok(());
    }

    let connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| history_error(&error))?;
    connection
        .execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;")
        .map_err(|error| history_error(&error))?;
    let page_size: i64 = connection
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .map_err(|error| history_error(&error))?;
    let page_count: i64 = connection
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .map_err(|error| history_error(&error))?;
    let page_size = u64::try_from(page_size).map_err(|_| LedgerError::new(R::Corruption))?;
    let page_count = u64::try_from(page_count).map_err(|_| LedgerError::new(R::Corruption))?;
    if page_size == 0 {
        return Err(LedgerError::new(R::Corruption));
    }
    if page_count > main_budget / page_size {
        return Err(LedgerError::new(R::CapacityProtected));
    }
    Ok(())
}

// A disk-backed SQLite transaction can copy every main-database page into its
// rollback journal. Keep the main database below 56 MiB and retain a separate
// 68 MiB per-transaction reserve (plus 4 MiB for journal framing), so even a
// whole-database rewrite cannot cross the aggregate 128 MiB ceiling.
pub(super) const HISTORY_SIDECAR_HEADROOM_BYTES: u64 = 72 * 1024 * 1024;
pub(super) const HISTORY_DISK_TRANSACTION_HEADROOM_BYTES: u64 = 68 * 1024 * 1024;

impl SqliteStore {
    /// Apply the main-database page ceiling before schema migration or any
    /// history mutation. Aggregate filesystem admission additionally accounts
    /// for every live WAL/journal/SHM sidecar.
    pub(super) fn configure_history_page_limit(
        &self,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, MAX_CHARGED_BYTES,
        };
        if self.history_allocation_kind != Some(HistoryAllocationKind::Platform) {
            return Ok(());
        }
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .map_err(|error| history_error(&error))?;
        let page_count: i64 = conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .map_err(|error| history_error(&error))?;
        let page_size = u64::try_from(page_size).map_err(|_| LedgerError::new(R::Corruption))?;
        let page_count = u64::try_from(page_count).map_err(|_| LedgerError::new(R::Corruption))?;
        if page_size == 0 {
            return Err(LedgerError::new(R::Corruption));
        }
        let main_budget = MAX_CHARGED_BYTES
            .checked_sub(HISTORY_SIDECAR_HEADROOM_BYTES)
            .ok_or_else(|| LedgerError::new(R::CapacityProtected))?;
        let max_pages = main_budget / page_size;
        if max_pages == 0 || page_count > max_pages {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        // Refuse before a legacy WAL checkpoint or journal-mode transition can
        // temporarily expand an already near-boundary allocation.
        if !self.history_growth_fits(&conn, 0)? {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        let applied: i64 = conn
            .query_row(&format!("PRAGMA max_page_count = {max_pages}"), [], |row| {
                row.get(0)
            })
            .map_err(|error| history_error(&error))?;
        let applied = u64::try_from(applied).map_err(|_| LedgerError::new(R::Corruption))?;
        if applied > max_pages {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        Ok(())
    }

    /// Apply platform-only rollback-journal policy only after the durable
    /// platform/migrating marker and schema transaction have committed.
    pub(super) fn configure_history_physical_limit(
        &self,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};
        if self.history_allocation_kind != Some(HistoryAllocationKind::Platform) {
            return Ok(());
        }
        self.configure_history_page_limit()?;
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        // A live reader can prevent WAL checkpointing while later writers keep
        // appending frames, so WAL plus max_page_count is not a hard physical
        // bound. Rollback journals serialize writers and contain at most one
        // before-image per main-database page. Disabling cache spill keeps the
        // corresponding write set bounded until the commit boundary.
        let journal_mode: String = conn
            .query_row("PRAGMA journal_mode = TRUNCATE", [], |row| row.get(0))
            .map_err(|error| history_error(&error))?;
        if !matches!(journal_mode.as_str(), "delete" | "truncate" | "persist") {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        conn.execute_batch(
            "PRAGMA synchronous = NORMAL;
             PRAGMA cache_spill = OFF;
             PRAGMA journal_size_limit = 0;",
        )
        .map_err(|error| history_error(&error))?;
        drop(conn);
        self.checkpoint_and_verify_history_size()?;
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        if !self.history_growth_fits(&conn, 0)? {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        Ok(())
    }

    pub(super) fn checkpoint_and_verify_history_size(
        &self,
    ) -> Result<(), bridge_core::workflow_history::LedgerError> {
        use bridge_core::workflow_history::{
            LedgerError, LedgerUnavailableReason as R, MAX_CHARGED_BYTES,
        };
        if self.history_allocation_kind != Some(HistoryAllocationKind::Platform) {
            return Ok(());
        }
        let conn = self.conn.lock().map_err(|_| LedgerError::new(R::Io))?;
        let (busy, _, _): (i64, i64, i64) = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(|error| history_error(&error))?;
        if busy != 0 {
            return Err(LedgerError::new(R::Locked));
        }
        drop(conn);
        if self.checked_history_file_bytes()? > MAX_CHARGED_BYTES {
            return Err(LedgerError::new(R::CapacityProtected));
        }
        Ok(())
    }

    /// The transaction is already durable, so a checkpoint failure must not be
    /// reported as a failed mutation. The next serialized mutation performs a
    /// strict preflight checkpoint before it can write again.
    pub(super) fn checkpoint_after_committed_history_mutation(&self, operation: &str) {
        if let Err(error) = self.checkpoint_and_verify_history_size() {
            tracing::warn!(
                target: "bridge_store::sqlite",
                operation,
                reason = error.reason.as_str(),
                "history mutation committed; post-commit checkpoint deferred"
            );
        }
    }
}
