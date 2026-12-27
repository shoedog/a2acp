use super::*;

pub(super) const TAGGED_V021_PROFILE_DOWNGRADE_DDL: &str = "
    DROP INDEX idx_tasks_artifact_retention;
    DROP INDEX idx_turn_log_retention;
    DROP TABLE harvest_sanitization_decisions_v1;
    DROP TABLE harvest_raw_records_v1;
    ALTER TABLE tasks DROP COLUMN last_artifact_ms;
    ALTER TABLE tasks DROP COLUMN artifacts_purged_at;
    ALTER TABLE turn_log DROP COLUMN usage_finalized_ms;
    ALTER TABLE turn_log DROP COLUMN usage_finalization_kind;
";

#[derive(Clone, Copy)]
pub(super) enum PreHistoryTaskStoreProfile {
    TaggedV021,
    ServedV021,
}

pub(super) fn create_pre_history_task_store_profile(
    conn: &rusqlite::Connection,
    profile: PreHistoryTaskStoreProfile,
) -> Result<(), SchemaMigrationError> {
    conn.execute_batch(SERVED_V021_PRE_HISTORY_SCHEMA_DDL)?;
    if matches!(profile, PreHistoryTaskStoreProfile::TaggedV021) {
        conn.execute_batch(TAGGED_V021_PROFILE_DOWNGRADE_DDL)?;
    }
    Ok(())
}

pub(super) fn pre_history_task_store_profile_fingerprint(
    profile: PreHistoryTaskStoreProfile,
) -> Result<SqliteSchemaFingerprint, SchemaMigrationError> {
    let expected = rusqlite::Connection::open_in_memory()?;
    create_pre_history_task_store_profile(&expected, profile)?;
    sqlite_schema_fingerprint(&expected)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HistoryAccountingSchema {
    V1,
    V2,
}

pub(super) fn validate_history_allocation_schema(
    conn: &rusqlite::Connection,
) -> Result<HistoryAccountingSchema, SchemaMigrationError> {
    let persisted: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master
             WHERE type='table' AND name='workflow_history_allocation'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let persisted = persisted.as_deref().and_then(schema_sql_tokens);
    if persisted == schema_sql_tokens(CANONICAL_HISTORY_ALLOCATION_DDL) {
        return Ok(HistoryAccountingSchema::V1);
    }
    if persisted
        == schema_sql_tokens(crate::history_accounting::CANONICAL_HISTORY_ALLOCATION_V2_DDL)
    {
        return Ok(HistoryAccountingSchema::V2);
    }
    Err(SchemaMigrationError::Validation(
        MigrationValidationError::AllocationSchema,
    ))
}

pub(super) fn validate_history_mutation_reserve_schema(
    conn: &rusqlite::Connection,
) -> Result<(), SchemaMigrationError> {
    let persisted: Option<String> = conn
        .query_row(
            "SELECT sql FROM sqlite_master
             WHERE type='table' AND name='workflow_history_mutation_reserve'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if persisted.as_deref().and_then(schema_sql_tokens)
        != schema_sql_tokens(crate::history_accounting::CANONICAL_HISTORY_MUTATION_RESERVE_DDL)
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationSchema,
        ));
    }

    let indexes = {
        let mut statement = conn.prepare("PRAGMA index_list(workflow_history_mutation_reserve)")?;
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
    if indexes.len() != 1 || indexes[0].1 != 1 || indexes[0].2 != "pk" || indexes[0].3 != 0 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationSchema,
        ));
    }
    let key_columns = {
        let mut statement = conn.prepare(&format!("PRAGMA index_xinfo('{}')", indexes[0].0))?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(5)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let keys = key_columns
        .into_iter()
        .filter(|(_, _, key)| *key == 1)
        .map(|(seq, name, _)| (seq, name))
        .collect::<Vec<_>>();
    if keys
        != vec![
            (0, Some("attempt_id".to_owned())),
            (1, Some("mutation_kind".to_owned())),
            (2, Some("ordinal".to_owned())),
        ]
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationSchema,
        ));
    }
    let separately_rooted_indexes: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_schema
         WHERE type='index' AND tbl_name='workflow_history_mutation_reserve'",
        [],
        |row| row.get(0),
    )?;
    if separately_rooted_indexes != 0 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationSchema,
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HistoryIdentityDispositionColumn {
    LegacySummaryAttached,
    HistoryDisposition,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UntaggedHistorySchema {
    PreHistoryTaskStore,
    History,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WritableHistorySchemaAdmission {
    Tagged(HistoryAllocationKind),
    Untagged(UntaggedHistorySchema),
    Absent,
}

pub(super) fn history_identity_disposition_column(
    conn: &rusqlite::Connection,
) -> Result<HistoryIdentityDispositionColumn, SchemaMigrationError> {
    let mut statement = conn.prepare("PRAGMA table_info(attempt_identities)")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<HashSet<_>, _>>()?;
    match (
        columns.contains("history_disposition"),
        columns.contains("summary_attached"),
    ) {
        (true, false) => Ok(HistoryIdentityDispositionColumn::HistoryDisposition),
        (false, true) => Ok(HistoryIdentityDispositionColumn::LegacySummaryAttached),
        _ => Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        )),
    }
}

pub(super) fn sqlite_table_columns(
    conn: &rusqlite::Connection,
    table: &str,
) -> Result<HashSet<String>, SchemaMigrationError> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<HashSet<_>, _>>()?;
    Ok(columns)
}

pub(super) fn sqlite_columns_are(columns: &HashSet<String>, expected: &[&str]) -> bool {
    columns.len() == expected.len() && expected.iter().all(|name| columns.contains(*name))
}

pub(super) fn validate_pre_history_task_store_schema(
    conn: &rusqlite::Connection,
) -> Result<(), SchemaMigrationError> {
    let corruption = || SchemaMigrationError::Validation(MigrationValidationError::Corruption);
    let actual = sqlite_schema_fingerprint(conn)?;
    let tagged =
        pre_history_task_store_profile_fingerprint(PreHistoryTaskStoreProfile::TaggedV021)?;
    let served =
        pre_history_task_store_profile_fingerprint(PreHistoryTaskStoreProfile::ServedV021)?;
    if actual != tagged && actual != served {
        return Err(corruption());
    }
    let user_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name NOT GLOB 'sqlite_*'",
        [],
        |row| row.get(0),
    )?;
    let batch_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='batch'",
        [],
        |row| row.get(0),
    )?;
    if batch_tables != 1 {
        return Err(corruption());
    }

    let sessions = sqlite_table_columns(conn, "sessions")?;
    let tasks = sqlite_table_columns(conn, "tasks")?;
    let checkpoints = sqlite_table_columns(conn, "task_node_checkpoints")?;
    let starts = sqlite_table_columns(conn, "task_node_starts")?;
    let journal = sqlite_table_columns(conn, "task_journal")?;
    let turns = sqlite_table_columns(conn, "turn_log")?;
    let batch = sqlite_table_columns(conn, "batch")?;

    if !sqlite_columns_are(
        &sessions,
        &[
            "task_id",
            "session_id",
            "pending_request_id",
            "pending_kind",
            "created_at",
            "peer_task_id",
            "cancel_requested",
            "fanout",
        ],
    ) || !sqlite_columns_are(
        &checkpoints,
        &[
            "task_id",
            "node_id",
            "output",
            "ok",
            "ts",
            "usage_json",
            "seq",
        ],
    ) || !sqlite_columns_are(&starts, &["task_id", "node_id", "seq", "ts"])
        || !sqlite_columns_are(&journal, &["task_id", "seq", "event_json"])
        || !sqlite_columns_are(
            &batch,
            &[
                "id",
                "workflow",
                "concurrency",
                "total",
                "status",
                "items_json",
                "error",
                "created_ms",
                "updated_ms",
            ],
        )
    {
        return Err(corruption());
    }

    const V021_TASK_COLUMNS: &[&str] = &[
        "id",
        "workflow",
        "status",
        "result",
        "error",
        "created_ms",
        "updated_ms",
        "input",
        "workflow_spec_json",
        "resume_attempts",
        "last_resume_ms",
        "session_cwd",
        "last_event_seq",
        "terminal_seq",
        "journal_complete_from_birth",
        "batch_id",
        "item_id",
    ];
    const SERVED_V021_TASK_COLUMNS: &[&str] = &[
        "id",
        "workflow",
        "status",
        "result",
        "error",
        "created_ms",
        "updated_ms",
        "last_artifact_ms",
        "artifacts_purged_at",
        "input",
        "workflow_spec_json",
        "resume_attempts",
        "last_resume_ms",
        "session_cwd",
        "last_event_seq",
        "terminal_seq",
        "journal_complete_from_birth",
        "batch_id",
        "item_id",
    ];
    const V021_TURN_COLUMNS: &[&str] = &[
        "turn_id",
        "session_id",
        "task_id",
        "workflow",
        "node",
        "attempt",
        "agent",
        "model",
        "effort",
        "mode",
        "prompt_id",
        "started_ms",
        "completed_ms",
        "latency_ms",
        "ttft_ms",
        "outcome",
        "failure_class",
        "input_tokens",
        "output_tokens",
        "thought_tokens",
        "cached_read_tokens",
        "cached_write_tokens",
        "cost_amount",
        "cost_currency",
        "traceparent",
    ];
    const SERVED_V021_TURN_COLUMNS: &[&str] = &[
        "turn_id",
        "session_id",
        "task_id",
        "workflow",
        "node",
        "attempt",
        "agent",
        "model",
        "effort",
        "mode",
        "prompt_id",
        "started_ms",
        "completed_ms",
        "latency_ms",
        "ttft_ms",
        "outcome",
        "failure_class",
        "input_tokens",
        "output_tokens",
        "thought_tokens",
        "cached_read_tokens",
        "cached_write_tokens",
        "cost_amount",
        "cost_currency",
        "traceparent",
        "usage_finalized_ms",
        "usage_finalization_kind",
    ];

    let harvest_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name IN (
             'harvest_raw_records_v1', 'harvest_sanitization_decisions_v1'
         )",
        [],
        |row| row.get(0),
    )?;
    let harvest_namespace_objects: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type IN ('table','view') AND (
             name COLLATE NOCASE='harvest_raw_records_v1'
             OR name COLLATE NOCASE='harvest_sanitization_decisions_v1'
         )",
        [],
        |row| row.get(0),
    )?;

    let tagged_v021 = user_tables == 7
        && harvest_tables == 0
        && harvest_namespace_objects == 0
        && sqlite_columns_are(&tasks, V021_TASK_COLUMNS)
        && sqlite_columns_are(&turns, V021_TURN_COLUMNS);
    let served_v021 = user_tables == 9
        && harvest_tables == 2
        && harvest_namespace_objects == 2
        && sqlite_columns_are(&tasks, SERVED_V021_TASK_COLUMNS)
        && sqlite_columns_are(&turns, SERVED_V021_TURN_COLUMNS);
    if tagged_v021 {
        return Ok(());
    }
    if !served_v021 {
        return Err(corruption());
    }

    let raw_harvest = sqlite_table_columns(conn, "harvest_raw_records_v1")?;
    let sanitization = sqlite_table_columns(conn, "harvest_sanitization_decisions_v1")?;
    if !sqlite_columns_are(
        &raw_harvest,
        &[
            "audit_id",
            "task_id",
            "run_id",
            "node_id",
            "attempt_id",
            "turn_id",
            "backend_id",
            "producer_id",
            "declared_capability_json",
            "raw_body",
            "raw_len_bytes",
            "raw_body_sha256",
            "prefix_attestation_json",
            "provenance_sha256",
            "created_at_ms",
        ],
    ) || !sqlite_columns_are(
        &sanitization,
        &[
            "audit_id",
            "mode",
            "decision",
            "reason",
            "node_id",
            "producer_id",
            "issuer_id",
            "raw_body_sha256",
            "effective_body_sha256",
            "raw_len_bytes",
            "effective_len_bytes",
            "cut_byte_offset",
            "provenance_sha256",
            "suspicious_threshold_percent",
            "created_at_ms",
        ],
    ) {
        return Err(corruption());
    }
    Ok(())
}

pub(super) fn validate_untagged_history_schema(
    conn: &rusqlite::Connection,
) -> Result<UntaggedHistorySchema, SchemaMigrationError> {
    if history_allocation_table_exists(conn)? {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationKind,
        ));
    }
    let task_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name IN (
             'sessions', 'tasks', 'task_node_checkpoints', 'task_node_starts',
             'task_journal', 'turn_log'
         )",
        [],
        |row| row.get(0),
    )?;
    if task_tables != 6 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    let history_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name IN (
             'task_attempt_locators', 'attempt_identities',
             'workflow_attempt_summaries', 'workflow_history_rewrite_reserve'
         )",
        [],
        |row| row.get(0),
    )?;
    let attachments: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name='workflow_history_attachment'",
        [],
        |row| row.get(0),
    )?;

    if history_tables == 0 {
        let history_namespace_objects: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type IN ('table','view') AND (
                 name COLLATE NOCASE='task_attempt_locators'
                 OR name COLLATE NOCASE='attempt_identities'
                 OR name COLLATE NOCASE='task_attempt_identities'
                 OR name COLLATE NOCASE='workflow_attempt_summaries'
                 OR name COLLATE NOCASE='workflow_history_attachment'
                 OR name COLLATE NOCASE='workflow_history_rewrite_reserve'
             )",
            [],
            |row| row.get(0),
        )?;
        if history_namespace_objects == 0 {
            validate_pre_history_task_store_schema(conn)?;
            return Ok(UntaggedHistorySchema::PreHistoryTaskStore);
        }
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    if history_tables != 4 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    for projection in [
        "SELECT task_id, session_id FROM sessions LIMIT 0",
        "SELECT id, workflow, status, result, error, created_ms, updated_ms FROM tasks LIMIT 0",
        "SELECT task_id, node_id, output, ok, ts FROM task_node_checkpoints LIMIT 0",
        "SELECT task_id, node_id, seq, ts FROM task_node_starts LIMIT 0",
        "SELECT task_id, seq, event_json FROM task_journal LIMIT 0",
        "SELECT turn_id, session_id, attempt, agent FROM turn_log LIMIT 0",
    ] {
        conn.prepare(projection)?;
    }
    for projection in [
        "SELECT task_id, locator_json FROM task_attempt_locators LIMIT 0",
        "SELECT attempt_id, execution_id, ordinal, task_id, owner_surface
         FROM attempt_identities LIMIT 0",
        "SELECT attempt_id, execution_id, parent_attempt_id, ordinal, task_id,
                workflow, task_class, surface, policy, workload_fingerprint,
                started_ms, completed_ms, status, outcome, degraded, pinned,
                charged_bytes, reservation_json, terminal_json
         FROM workflow_attempt_summaries LIMIT 0",
        "SELECT singleton, reserve FROM workflow_history_rewrite_reserve LIMIT 0",
    ] {
        conn.prepare(projection)?;
    }
    history_identity_disposition_column(conn)?;
    if attachments == 1 {
        conn.prepare("SELECT attempt_id, charged_bytes FROM workflow_history_attachment LIMIT 0")?;
    }
    Ok(UntaggedHistorySchema::History)
}

pub(super) fn validate_untagged_history_schema_path(
    path: &std::path::Path,
) -> Result<UntaggedHistorySchema, bridge_core::workflow_history::LedgerError> {
    let mut connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| history_error(&error))?;
    connection
        .execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;")
        .map_err(|error| history_error(&error))?;
    let tx = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
        .map_err(|error| history_error(&error))?;
    let disposition =
        validate_untagged_history_schema(&tx).map_err(|error| schema_migration_error(&error))?;
    tx.commit().map_err(|error| history_error(&error))?;
    Ok(disposition)
}

pub(super) fn accounting_validation_error(
    error: bridge_core::workflow_history::LedgerError,
) -> SchemaMigrationError {
    use bridge_core::workflow_history::LedgerUnavailableReason as R;
    let kind = match error.reason {
        R::UnsupportedConfiguration => MigrationValidationError::UnsupportedConfiguration,
        R::CapacityProtected => MigrationValidationError::CapacityProtected,
        R::Corruption => MigrationValidationError::Corruption,
        _ => MigrationValidationError::AllocationSchema,
    };
    SchemaMigrationError::Validation(kind)
}

pub(super) fn validate_v2_allocation_namespace(
    conn: &rusqlite::Connection,
) -> Result<(), SchemaMigrationError> {
    use crate::history_accounting::HISTORY_ALLOCATION_TABLES_V2;

    let names = HISTORY_ALLOCATION_TABLES_V2
        .iter()
        .copied()
        .collect::<HashSet<_>>();
    let is_reserved_history_name = |name: &str| {
        let name = name.to_ascii_lowercase();
        name.starts_with("workflow_history_") || name.starts_with("workflow_attempt_")
    };
    let is_history_root = |name: &str| {
        names
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(name))
    };
    let is_authority_root = |name: &str| {
        name.eq_ignore_ascii_case("attempt_identities")
            || name.eq_ignore_ascii_case("task_attempt_locators")
    };
    let objects = {
        let mut statement = conn.prepare(
            "SELECT type, name, tbl_name FROM sqlite_schema
             WHERE type IN ('table','index','trigger')
             ORDER BY type, name",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (object_type, name, table) in objects {
        let invalid = match object_type.as_str() {
            "table" => is_reserved_history_name(&name) && !names.contains(name.as_str()),
            "index" => is_reserved_history_name(&name) && !names.contains(table.as_str()),
            // A trigger can dirty roots that are not visible from the top-level
            // statement; V2 admits none on history or its co-mutated authority.
            "trigger" => {
                is_reserved_history_name(&name)
                    || is_history_root(&table)
                    || is_authority_root(&table)
            }
            _ => true,
        };
        if invalid {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::AllocationSchema,
            ));
        }
    }
    let tables = {
        let mut statement =
            conn.prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for table in tables {
        if table.to_ascii_lowercase().starts_with("sqlite_") {
            continue;
        }
        let child_is_history = is_history_root(&table);
        let mut statement = conn.prepare("SELECT \"table\" FROM pragma_foreign_key_list(?1)")?;
        let rows = statement.query_map(rusqlite::params![table], |row| row.get::<_, String>(0))?;
        for target in rows {
            let target = target?;
            if child_is_history != is_history_root(&target) {
                return Err(SchemaMigrationError::Validation(
                    MigrationValidationError::AllocationSchema,
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn validate_v2_ticket_roster(
    conn: &rusqlite::Connection,
    tickets: &[crate::history_accounting::MutationTicketV2],
    current_reserve: u64,
) -> Result<(), SchemaMigrationError> {
    use crate::history_accounting::{
        MutationKindV2 as Kind, MAINTENANCE_TICKET_OWNER, OPERATOR_TICKET_OWNER,
        TICKET_STATE_RESERVED,
    };
    use bridge_core::execution_policy::{FanOutPolicyV1, FrozenWorkflowControlsV1};
    use bridge_core::workflow_history::{
        WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1, WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3,
    };

    let corruption = || SchemaMigrationError::Validation(MigrationValidationError::Corruption);
    let summaries = {
        let mut statement = conn.prepare(
            "SELECT attempt_id, evidence_schema_version, status,
                    reservation_json, structured_reservation_json, controls_json, controls_fingerprint
             FROM workflow_attempt_summaries ORDER BY attempt_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    let mut expected = HashMap::<String, HashSet<(i64, u32)>>::new();
    for (
        attempt_id,
        evidence_schema_version,
        _status,
        reservation_json,
        structured_json,
        controls_json,
        controls_fingerprint,
    ) in summaries
    {
        let Some(reservation_json) = reservation_json else {
            if evidence_schema_version != 0
                || structured_json.is_some()
                || controls_json.is_some()
                || controls_fingerprint.is_some()
            {
                return Err(corruption());
            }
            continue;
        };
        match evidence_schema_version {
            0 => {
                if structured_json.is_some()
                    || controls_json.is_some()
                    || controls_fingerprint.is_some()
                {
                    return Err(corruption());
                }
                let reservation: bridge_core::workflow_history::AttemptReservation =
                    serde_json::from_str(&reservation_json).map_err(|_| corruption())?;
                reservation.validate().map_err(|_| corruption())?;
                if serde_json::to_string(&reservation).map_err(|_| corruption())?
                    != reservation_json
                    || reservation.identity.attempt_id.as_str() != attempt_id
                {
                    return Err(corruption());
                }
                // Migrated schema-0 rows predate structured mutation tickets.
                // Their absence is intentional, so they contribute no roster.
            }
            value if value == i64::from(WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V1) => {
                let structured_json = structured_json.ok_or_else(corruption)?;
                let reservation: bridge_core::workflow_history::AttemptReservationV2 =
                    serde_json::from_str(&structured_json).map_err(|_| corruption())?;
                reservation.validate().map_err(|_| corruption())?;
                let canonical_structured =
                    serde_json::to_string(&reservation).map_err(|_| corruption())?;
                if canonical_structured != structured_json
                    || serde_json::to_string(&reservation.reservation).map_err(|_| corruption())?
                        != reservation_json
                    || reservation.reservation.identity.attempt_id.as_str() != attempt_id
                    || controls_json.as_deref() != Some(reservation.controls_json.as_str())
                    || controls_fingerprint.as_deref()
                        != Some(reservation.controls_fingerprint.as_str())
                {
                    return Err(corruption());
                }
                let controls: FrozenWorkflowControlsV1 =
                    serde_json::from_str(controls_json.as_deref().ok_or_else(corruption)?)
                        .map_err(|_| corruption())?;
                let roster = expected.entry(attempt_id).or_default();
                for kind in [
                    Kind::Admission,
                    Kind::PromptAcceptance,
                    Kind::AttemptTerminal,
                    Kind::CleanupSettlement,
                    Kind::FinalActivity,
                    Kind::BootReconciliation,
                ] {
                    roster.insert((kind.code(), 0));
                }
                if !matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent) {
                    roster.insert((Kind::TriggerBarrier.code(), 0));
                }
                for node in reservation.nodes {
                    roster.insert((Kind::NodeTerminal.code(), node.sorted_ordinal));
                }
            }
            value if value == i64::from(WORKFLOW_HISTORY_EVIDENCE_SCHEMA_V3) => {
                let structured_json = structured_json.ok_or_else(corruption)?;
                let reservation: bridge_core::workflow_history::AttemptReservationV3 =
                    serde_json::from_str(&structured_json).map_err(|_| corruption())?;
                reservation.validate().map_err(|_| corruption())?;
                if serde_json::to_string(&reservation).map_err(|_| corruption())? != structured_json
                    || serde_json::to_string(&reservation.reservation).map_err(|_| corruption())?
                        != reservation_json
                    || controls_json.as_deref() != Some(reservation.controls_json.as_str())
                    || controls_fingerprint.as_deref()
                        != Some(reservation.controls_fingerprint.as_str())
                    || reservation.reservation.identity.attempt_id.as_str() != attempt_id
                {
                    return Err(corruption());
                }
                let controls: FrozenWorkflowControlsV1 =
                    serde_json::from_str(&reservation.controls_json).map_err(|_| corruption())?;
                let roster = expected.entry(attempt_id).or_default();
                for kind in [
                    Kind::Admission,
                    Kind::PromptAcceptance,
                    Kind::AttemptTerminal,
                    Kind::FinalActivity,
                    Kind::BootReconciliation,
                ] {
                    roster.insert((kind.code(), 0));
                }
                if !matches!(controls.fan_out, FanOutPolicyV1::BoundedIndependent) {
                    roster.insert((Kind::TriggerBarrier.code(), 0));
                }
                for node in reservation.nodes {
                    roster.insert((Kind::NodeTerminal.code(), node.sorted_ordinal));
                    roster.insert((Kind::CleanupSettlement.code(), node.sorted_ordinal));
                }
            }
            _ => return Err(corruption()),
        }
    }

    let mut actual = HashMap::<String, HashSet<(i64, u32)>>::new();
    for ticket in tickets {
        if ticket.attempt_id == MAINTENANCE_TICKET_OWNER {
            if ticket.kind != Kind::Retention
                || (ticket.state == TICKET_STATE_RESERVED && ticket.reserve != current_reserve)
            {
                return Err(corruption());
            }
            continue;
        }
        if ticket.attempt_id == OPERATOR_TICKET_OWNER {
            if ticket.state == TICKET_STATE_RESERVED {
                return Err(corruption());
            }
            continue;
        }
        bridge_core::ids::AttemptId::parse(ticket.attempt_id.clone()).map_err(|_| corruption())?;
        if ticket.state == TICKET_STATE_RESERVED && ticket.reserve != current_reserve {
            return Err(corruption());
        }
        actual
            .entry(ticket.attempt_id.clone())
            .or_default()
            .insert((ticket.kind.code(), ticket.ordinal));
    }
    if actual != expected {
        return Err(corruption());
    }
    Ok(())
}

pub(super) fn validate_tagged_history_allocation_v2(
    conn: &rusqlite::Connection,
    expected_kind: HistoryAllocationKind,
    allow_platform_migrating: bool,
) -> Result<(), SchemaMigrationError> {
    use crate::history_accounting as accounting;

    accounting::validate_auto_vacuum(conn).map_err(accounting_validation_error)?;
    accounting::validate_only_main_writable_database(conn).map_err(accounting_validation_error)?;
    let regime = accounting::journal_regime(conn).map_err(accounting_validation_error)?;
    validate_v2_allocation_namespace(conn)?;
    let allocation = accounting::read_allocation_v2(conn)
        .map_err(accounting_validation_error)?
        .ok_or(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ))?;
    allocation
        .validate_shape(regime)
        .map_err(accounting_validation_error)?;
    let actual_kind = match allocation.allocation_kind {
        accounting::ALLOCATION_KIND_CONFIGURED => HistoryAllocationKind::Configured,
        accounting::ALLOCATION_KIND_PLATFORM => HistoryAllocationKind::Platform,
        _ => {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        }
    };
    let state_is_valid = allocation.allocation_state == accounting::ALLOCATION_STATE_READY
        || (actual_kind == HistoryAllocationKind::Platform
            && allow_platform_migrating
            && allocation.allocation_state == accounting::ALLOCATION_STATE_MIGRATING);
    if actual_kind != expected_kind || !state_is_valid {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationKind,
        ));
    }

    let (summaries, attachments, terminals, invalid_statuses): (i64, i64, i64, i64) = conn
        .query_row(
            "SELECT
             (SELECT COUNT(*) FROM workflow_attempt_summaries),
             (SELECT COUNT(*) FROM workflow_history_attachment),
             (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE status='terminal'),
             (SELECT COUNT(*) FROM workflow_attempt_summaries
              WHERE status NOT IN ('active','terminal'))",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    if summaries < 0
        || attachments != summaries
        || terminals < 0
        || terminals > summaries
        || invalid_statuses != 0
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    let bad_rows: i64 = conn.query_row(
        "SELECT COUNT(*)
         FROM workflow_attempt_summaries summary
         LEFT JOIN workflow_history_attachment attachment
           ON attachment.attempt_id=summary.attempt_id
         LEFT JOIN attempt_identities identity
           ON identity.attempt_id=summary.attempt_id
         WHERE attachment.attempt_id IS NULL OR attachment.charged_bytes<>1024
            OR identity.attempt_id IS NULL OR identity.history_disposition<>1",
        [],
        |row| row.get(0),
    )?;
    if bad_rows != 0
        || allocation.slots_used
            != u64::try_from(summaries).map_err(|_| {
                SchemaMigrationError::Validation(MigrationValidationError::Corruption)
            })?
        || allocation.terminal_rows
            != u64::try_from(terminals).map_err(|_| {
                SchemaMigrationError::Validation(MigrationValidationError::Corruption)
            })?
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }

    let measured = accounting::measure_history_pages(conn).map_err(accounting_validation_error)?;
    let current_reserve =
        accounting::future_mutation_reserve(regime, measured.pages, measured.page_size)
            .map_err(accounting_validation_error)?;
    let tickets = accounting::read_mutation_tickets(conn).map_err(accounting_validation_error)?;
    validate_v2_ticket_roster(conn, &tickets, current_reserve)?;
    let components =
        accounting::ticket_components(regime, &tickets).map_err(accounting_validation_error)?;
    if allocation.history_page_bytes != measured.bytes
        || allocation.future_wal_reserve_bytes != components.future_wal_reserve_bytes
        || allocation.wal_debt_bytes != components.wal_debt_bytes
        || allocation.maintenance_reserve_bytes != components.maintenance_reserve_bytes
        || allocation.transient_journal_reserve_bytes != components.transient_journal_reserve_bytes
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    Ok(())
}

pub(super) fn validate_tagged_history_allocation(
    conn: &rusqlite::Connection,
    expected_kind: HistoryAllocationKind,
    allow_platform_migrating: bool,
) -> Result<(), SchemaMigrationError> {
    use bridge_core::workflow_history::{
        CONFIGURED_SLOT_CHARGE, HISTORY_ATTACHMENT_CHARGE, MAX_CHARGED_BYTES, MAX_TERMINAL_ROWS,
        RETAINED_SUMMARY_CHARGE,
    };

    if !history_allocation_table_exists(conn)? {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    let accounting_schema = validate_history_allocation_schema(conn)?;
    let mutation_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name='workflow_history_mutation_reserve'",
        [],
        |row| row.get(0),
    )?;
    if mutation_tables == 1 {
        validate_history_mutation_reserve_schema(conn)?;
    } else if mutation_tables != 0 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationSchema,
        ));
    }
    if accounting_schema == HistoryAccountingSchema::V2 {
        if mutation_tables != 1 {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::AllocationSchema,
            ));
        }
        return validate_tagged_history_allocation_v2(
            conn,
            expected_kind,
            allow_platform_migrating,
        );
    }
    let allocation_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM workflow_history_allocation",
        [],
        |row| row.get(0),
    )?;
    if allocation_rows != 1 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    let row: Option<HistoryAllocationRow> = conn
        .query_row(
            "SELECT allocation_kind, allocation_state, accounting_version,
                    byte_limit, slot_limit, summary_charge, attachment_charge,
                    charged_bytes, slots_used, terminal_rows
             FROM workflow_history_allocation WHERE singleton=1",
            [],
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
                ))
            },
        )
        .optional()
        .map_err(tagged_allocation_row_error)?;
    let Some((
        kind,
        state,
        version,
        byte_limit,
        slot_limit,
        summary_charge,
        attachment_charge,
        charged_bytes,
        slots_used,
        terminal_rows,
    )) = row
    else {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    };
    let actual_kind = HistoryAllocationKind::parse(&kind).ok_or(
        SchemaMigrationError::Validation(MigrationValidationError::Corruption),
    )?;
    if !matches!(state.as_str(), "migrating" | "ready") {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    if version != 1
        || byte_limit != i64::try_from(MAX_CHARGED_BYTES).unwrap_or(i64::MAX)
        || slot_limit != i64::try_from(MAX_TERMINAL_ROWS).unwrap_or(i64::MAX)
        || summary_charge != i64::try_from(RETAINED_SUMMARY_CHARGE).unwrap_or(i64::MAX)
        || attachment_charge != i64::try_from(HISTORY_ATTACHMENT_CHARGE).unwrap_or(i64::MAX)
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    if charged_bytes < 0
        || charged_bytes > i64::try_from(MAX_CHARGED_BYTES).unwrap_or(i64::MAX)
        || slots_used < 0
        || slots_used > i64::try_from(MAX_TERMINAL_ROWS).unwrap_or(i64::MAX)
        || terminal_rows < 0
        || terminal_rows > slots_used
    {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }

    #[cfg(test)]
    tagged_validation_after_metadata();

    let required_tables: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type='table' AND name IN (
             'workflow_attempt_summaries',
             'workflow_history_attachment',
             'attempt_identities',
             'task_attempt_locators'
         )",
        [],
        |row| row.get(0),
    )?;
    if required_tables != 4 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }
    let locators = {
        let mut statement = conn
            .prepare("SELECT task_id, locator_json FROM task_attempt_locators ORDER BY task_id")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for (task_id, json) in locators {
        let locator: bridge_core::task_store::TaskAttemptLocator = serde_json::from_str(&json)
            .map_err(|_| SchemaMigrationError::Validation(MigrationValidationError::Corruption))?;
        if locator.identity.execution_id.as_str() != task_id {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        }
        let identity: Option<AttemptIdentityAuthorityRow> = conn
            .query_row(
                "SELECT execution_id, ordinal, task_id, owner_surface,
                        history_disposition, history_unavailable_reason
                 FROM attempt_identities WHERE attempt_id=?1",
                rusqlite::params![locator.identity.attempt_id.as_str()],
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
            .optional()?;
        let Some((execution, ordinal, identity_task, surface, disposition, reason)) = identity
        else {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        };
        let marker = locator
            .telemetry_unavailable
            .map(|unavailable| unavailable.as_str());
        let disposition_coherent = match disposition {
            0 => reason.is_none() && marker.is_none(),
            1 => reason.is_none(),
            2 => reason.as_deref() == marker && marker.is_some(),
            _ => false,
        };
        if execution != locator.identity.execution_id.as_str()
            || ordinal != i64::from(locator.identity.ordinal)
            || identity_task.as_deref() != Some(task_id.as_str())
            || surface != "served_task"
            || !disposition_coherent
        {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        }
    }
    let structural_corruption: i64 = conn.query_row(
        "SELECT COUNT(*)
         FROM workflow_attempt_summaries summary
         LEFT JOIN workflow_history_attachment attachment
           ON attachment.attempt_id=summary.attempt_id
         LEFT JOIN attempt_identities identity
           ON identity.attempt_id=summary.attempt_id
         WHERE summary.status NOT IN ('active','terminal')
            OR attachment.attempt_id IS NULL
            OR attachment.charged_bytes<>1024
            OR identity.attempt_id IS NULL
            OR identity.history_disposition<>1",
        [],
        |row| row.get(0),
    )?;
    let orphan_attachments: i64 = conn.query_row(
        "SELECT COUNT(*) FROM workflow_history_attachment attachment
         LEFT JOIN workflow_attempt_summaries summary
           ON summary.attempt_id=attachment.attempt_id
         WHERE summary.attempt_id IS NULL",
        [],
        |row| row.get(0),
    )?;
    if structural_corruption != 0 || orphan_attachments != 0 {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::Corruption,
        ));
    }

    if actual_kind == HistoryAllocationKind::Platform {
        if charged_bytes != 0 || slots_used != 0 || terminal_rows != 0 {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        }
    } else {
        let (summaries, attachments, terminals, invalid_statuses): (i64, i64, i64, i64) = conn
            .query_row(
                "SELECT
                 (SELECT COUNT(*) FROM workflow_attempt_summaries),
                 (SELECT COUNT(*) FROM workflow_history_attachment),
                 (SELECT COUNT(*) FROM workflow_attempt_summaries WHERE status='terminal'),
                 (SELECT COUNT(*) FROM workflow_attempt_summaries
                  WHERE status NOT IN ('active','terminal'))",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        let bad_summaries: i64 = conn.query_row(
            "SELECT COUNT(*)
         FROM workflow_attempt_summaries summary
         LEFT JOIN workflow_history_attachment attachment
           ON attachment.attempt_id=summary.attempt_id
         LEFT JOIN attempt_identities identity
           ON identity.attempt_id=summary.attempt_id
         WHERE summary.charged_bytes<>16384
            OR attachment.attempt_id IS NULL
            OR attachment.charged_bytes<>1024
            OR identity.attempt_id IS NULL
            OR identity.history_disposition<>1",
            [],
            |row| row.get(0),
        )?;
        let orphan_attachments: i64 = conn.query_row(
            "SELECT COUNT(*)
         FROM workflow_history_attachment attachment
         LEFT JOIN workflow_attempt_summaries summary
           ON summary.attempt_id=attachment.attempt_id
         WHERE summary.attempt_id IS NULL",
            [],
            |row| row.get(0),
        )?;
        let expected_charge =
            summaries.checked_mul(i64::try_from(CONFIGURED_SLOT_CHARGE).unwrap_or(i64::MAX));
        if summaries < 0
            || attachments != summaries
            || terminals < 0
            || terminals > summaries
            || invalid_statuses != 0
            || bad_summaries != 0
            || orphan_attachments != 0
            || slots_used != summaries
            || terminal_rows != terminals
            || expected_charge != Some(charged_bytes)
        {
            return Err(SchemaMigrationError::Validation(
                MigrationValidationError::Corruption,
            ));
        }
    }

    let valid_state = state == "ready"
        || (actual_kind == HistoryAllocationKind::Platform
            && allow_platform_migrating
            && state == "migrating");
    if actual_kind != expected_kind || !valid_state {
        return Err(SchemaMigrationError::Validation(
            MigrationValidationError::AllocationKind,
        ));
    }
    Ok(())
}

pub(super) fn validate_history_allocation_path(
    path: &std::path::Path,
    expected_kind: HistoryAllocationKind,
    allow_platform_migrating: bool,
) -> Result<(), bridge_core::workflow_history::LedgerError> {
    let mut connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| history_error(&error))?;
    connection
        .execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;")
        .map_err(|error| history_error(&error))?;
    let tx = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
        .map_err(|error| history_error(&error))?;
    validate_tagged_history_allocation(&tx, expected_kind, allow_platform_migrating)
        .map_err(|error| schema_migration_error(&error))?;
    tx.commit().map_err(|error| history_error(&error))?;
    Ok(())
}

pub(super) fn prevalidate_tagged_history_path(
    path: &std::path::Path,
    expected_kind: Option<HistoryAllocationKind>,
    allow_platform_migrating: bool,
) -> Result<Option<HistoryAllocationKind>, bridge_core::workflow_history::LedgerError> {
    let database_exists = preflight_history_path(path)?;
    if !database_exists {
        return Ok(None);
    }
    #[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
    history_prevalidation_pause(path)?;
    let canonical_path = canonical_history_path(path)?;
    if expected_kind == Some(HistoryAllocationKind::Configured)
        && !prevalidate_configured_history_modes(&canonical_path)?
    {
        return Ok(None);
    }
    let Some(actual_kind) = probe_history_allocation_kind(&canonical_path)? else {
        return Ok(None);
    };
    if actual_kind == HistoryAllocationKind::Configured
        && expected_kind != Some(HistoryAllocationKind::Configured)
        && !prevalidate_configured_history_modes(&canonical_path)?
    {
        return Ok(None);
    }
    validate_history_allocation_path(
        &canonical_path,
        actual_kind,
        allow_platform_migrating && actual_kind == HistoryAllocationKind::Platform,
    )?;
    if expected_kind.is_some_and(|expected| expected != actual_kind) {
        return Err(bridge_core::workflow_history::LedgerError::new(
            bridge_core::workflow_history::LedgerUnavailableReason::Migration,
        ));
    }
    Ok(Some(actual_kind))
}

pub(super) fn prevalidate_configured_history_modes(
    path: &std::path::Path,
) -> Result<bool, bridge_core::workflow_history::LedgerError> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(history_io_error_with_permission(
                &error,
                bridge_core::workflow_history::LedgerUnavailableReason::Open,
                bridge_core::workflow_history::LedgerUnavailableReason::Permission,
            ));
        }
    };
    if metadata.len() == 0 {
        return Ok(true);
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
    crate::history_accounting::validate_auto_vacuum(&connection)?;
    // The journal mode is part of the configured proof too. Reading it through
    // the no-create connection cannot transition modes or create business rows.
    crate::history_accounting::journal_regime(&connection)?;
    crate::history_accounting::validate_only_main_writable_database(&connection)?;
    Ok(true)
}

pub(super) fn probe_history_allocation_kind_snapshot(
    connection: &rusqlite::Connection,
) -> Result<Option<HistoryAllocationKind>, bridge_core::workflow_history::LedgerError> {
    use bridge_core::workflow_history::{LedgerError, LedgerUnavailableReason as R};

    let table_exists = history_allocation_table_exists(connection)
        .map_err(|error| schema_migration_error(&error))?;
    if !table_exists {
        return Ok(None);
    }
    let accounting_schema = validate_history_allocation_schema(connection)
        .map_err(|error| schema_migration_error(&error))?;
    let allocation_rows: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM workflow_history_allocation",
            [],
            |row| row.get(0),
        )
        .map_err(|error| history_migration_error(&error))?;
    if allocation_rows != 1 {
        return Err(LedgerError::new(R::Corruption));
    }
    match accounting_schema {
        HistoryAccountingSchema::V1 => {
            let persisted: Option<(String, String)> = connection
                .query_row(
                    "SELECT allocation_kind, allocation_state
                     FROM workflow_history_allocation WHERE singleton=1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| {
                    if sqlite_persisted_value_is_invalid(&error) {
                        LedgerError::new(R::Corruption)
                    } else {
                        history_migration_error(&error)
                    }
                })?;
            let Some((kind, state)) = persisted else {
                return Err(LedgerError::new(R::Corruption));
            };
            if !matches!(state.as_str(), "migrating" | "ready") {
                return Err(LedgerError::new(R::Corruption));
            }
            HistoryAllocationKind::parse(&kind)
                .map(Some)
                .ok_or_else(|| LedgerError::new(R::Corruption))
        }
        HistoryAccountingSchema::V2 => {
            let persisted: Option<(i64, i64)> = connection
                .query_row(
                    "SELECT allocation_kind, allocation_state
                     FROM workflow_history_allocation WHERE singleton=1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|error| history_attempt_read_error(&error))?;
            let Some((kind, state)) = persisted else {
                return Err(LedgerError::new(R::Corruption));
            };
            if !matches!(
                state,
                crate::history_accounting::ALLOCATION_STATE_MIGRATING
                    | crate::history_accounting::ALLOCATION_STATE_READY
            ) {
                return Err(LedgerError::new(R::Corruption));
            }
            match kind {
                crate::history_accounting::ALLOCATION_KIND_CONFIGURED => {
                    Ok(Some(HistoryAllocationKind::Configured))
                }
                crate::history_accounting::ALLOCATION_KIND_PLATFORM => {
                    Ok(Some(HistoryAllocationKind::Platform))
                }
                _ => Err(LedgerError::new(R::Corruption)),
            }
        }
    }
}

pub(super) fn probe_history_allocation_kind(
    path: &std::path::Path,
) -> Result<Option<HistoryAllocationKind>, bridge_core::workflow_history::LedgerError> {
    let database_exists = preflight_history_path(path)?;
    if !database_exists {
        return Ok(None);
    }
    let mut connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| history_error(&error))?;
    connection
        .execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;")
        .map_err(|error| history_error(&error))?;
    let tx = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)
        .map_err(|error| history_error(&error))?;
    let kind = probe_history_allocation_kind_snapshot(&tx)?;
    tx.commit().map_err(|error| history_error(&error))?;
    Ok(kind)
}
