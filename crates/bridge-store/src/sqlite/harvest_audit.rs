use super::*;

#[async_trait::async_trait]
impl HarvestAuditStore for SqliteStore {
    async fn commit_bundle(
        &self,
        raw: HarvestRawRecordV1,
        decision: HarvestSanitizationDecisionV1,
    ) -> Result<HarvestAuditCommit, HarvestAuditStoreError> {
        bridge_core::task_store::validate_harvest_bundle_shape(&raw, &decision)?;
        let raw_len_i64 = u64_to_i64_harvest(raw.raw_len_bytes, "raw_len_bytes")?;
        let effective_len_i64 =
            u64_to_i64_harvest(decision.effective_len_bytes, "effective_len_bytes")?;
        let decision_raw_len_i64 =
            u64_to_i64_harvest(decision.raw_len_bytes, "decision.raw_len_bytes")?;
        let cut_i64 = decision
            .cut_byte_offset
            .map(|v| u64_to_i64_harvest(v, "cut_byte_offset"))
            .transpose()?;
        let declared_capability_json = serde_json::to_string(&raw.declared_capability)
            .map_err(|e| HarvestAuditStoreError::Encoding(e.to_string()))?;
        let prefix_attestation_json = serde_json::to_string(&raw.prefix_attestation)
            .map_err(|e| HarvestAuditStoreError::Encoding(e.to_string()))?;

        let conn = self.conn.lock().unwrap();
        let tx = immediate_transaction(&conn)
            .map_err(|e| HarvestAuditStoreError::Persistence(Box::new(e)))?;
        let existing_by_audit = tx
            .query_row(
                &format!("{HARVEST_BUNDLE_SELECT} WHERE r.audit_id=?1"),
                rusqlite::params![raw.audit_id.as_str()],
                row_to_harvest_bundle,
            )
            .optional()
            .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?;
        if let Some(existing) = existing_by_audit {
            if existing.raw == raw && existing.decision == decision {
                tx.commit()
                    .map_err(|e| HarvestAuditStoreError::Persistence(Box::new(e)))?;
                return Ok(HarvestAuditCommit::AlreadyPresentIdentical);
            }
            return Err(HarvestAuditStoreError::IntegrityConflict {
                audit_id: raw.audit_id,
            });
        }

        let (run_id, node_id, attempt_id, turn_id) = harvest_attempt_key(&raw);
        let existing_attempt: Option<String> = tx
            .query_row(
                "SELECT audit_id FROM harvest_raw_records_v1
                 WHERE run_id=?1 AND node_id=?2 AND attempt_id=?3 AND turn_id=?4",
                rusqlite::params![run_id, node_id, attempt_id, turn_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?;
        if existing_attempt.is_some() {
            return Err(HarvestAuditStoreError::IntegrityConflict {
                audit_id: raw.audit_id,
            });
        }

        let created_at_ms = durable_retention_ms((self.now_ms)());
        tx.execute(
            "INSERT INTO harvest_raw_records_v1(
                audit_id, task_id, run_id, node_id, attempt_id, turn_id, backend_id,
                producer_id, declared_capability_json, raw_body, raw_len_bytes,
                raw_body_sha256, prefix_attestation_json, provenance_sha256, created_at_ms
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            rusqlite::params![
                raw.audit_id.as_str(),
                raw.task_id.as_str(),
                raw.run_id.as_str(),
                raw.node_id.as_str(),
                i64::from(raw.attempt_id),
                raw.turn_id.as_str(),
                raw.backend_id.as_str(),
                raw.producer_id.as_str(),
                declared_capability_json,
                raw.raw_body.as_str(),
                raw_len_i64,
                raw.raw_body_sha256.as_slice(),
                prefix_attestation_json,
                raw.provenance_sha256.as_slice(),
                created_at_ms,
            ],
        )
        .map_err(|e| HarvestAuditStoreError::Persistence(Box::new(e)))?;
        tx.execute(
            "INSERT INTO harvest_sanitization_decisions_v1(
                audit_id, mode, decision, reason, node_id, producer_id, issuer_id,
                raw_body_sha256, effective_body_sha256, raw_len_bytes, effective_len_bytes,
                cut_byte_offset, provenance_sha256, suspicious_threshold_percent, created_at_ms
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            rusqlite::params![
                decision.audit_id.as_str(),
                harvest_mode_as_str(decision.mode),
                harvest_decision_as_str(decision.decision),
                decision.reason.as_deref(),
                decision.node_id.as_str(),
                decision.producer_id.as_str(),
                decision.issuer_id.as_deref(),
                decision.raw_body_sha256.as_slice(),
                decision.effective_body_sha256.as_slice(),
                decision_raw_len_i64,
                effective_len_i64,
                cut_i64,
                decision.provenance_sha256.as_slice(),
                i64::from(decision.suspicious_threshold_percent),
                created_at_ms,
            ],
        )
        .map_err(|e| HarvestAuditStoreError::Persistence(Box::new(e)))?;
        tx.commit()
            .map_err(|e| HarvestAuditStoreError::Persistence(Box::new(e)))?;
        Ok(HarvestAuditCommit::Inserted)
    }

    async fn get_by_audit_id(
        &self,
        audit_id: &str,
    ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            &format!("{HARVEST_BUNDLE_SELECT} WHERE r.audit_id=?1"),
            rusqlite::params![audit_id],
            row_to_harvest_bundle,
        )
        .optional()
        .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))
    }

    async fn get_by_attempt_key(
        &self,
        run_id: &str,
        node_id: &str,
        attempt_id: u32,
        turn_id: &str,
    ) -> Result<Option<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            &format!(
                "{HARVEST_BUNDLE_SELECT}
                 WHERE r.run_id=?1 AND r.node_id=?2 AND r.attempt_id=?3 AND r.turn_id=?4"
            ),
            rusqlite::params![run_id, node_id, i64::from(attempt_id), turn_id],
            row_to_harvest_bundle,
        )
        .optional()
        .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))
    }

    async fn list_by_task_id(
        &self,
        task_id: &str,
        after_audit_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<HarvestAuditBundleV1>, HarvestAuditStoreError> {
        let conn = self.conn.lock().unwrap();
        let cursor = match after_audit_id {
            Some(after) => conn
                .query_row(
                    "SELECT created_at_ms, audit_id
                     FROM harvest_raw_records_v1
                     WHERE task_id=?1 AND audit_id=?2",
                    rusqlite::params![task_id, after],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?,
            None => None,
        };
        if after_audit_id.is_some() && cursor.is_none() {
            return Ok(Vec::new());
        }

        let mut out = Vec::new();
        match cursor {
            Some((created_at_ms, audit_id)) => {
                let mut stmt = conn
                    .prepare(&format!(
                        "{HARVEST_BUNDLE_SELECT}
                         WHERE r.task_id=?1
                           AND (r.created_at_ms > ?2
                                OR (r.created_at_ms = ?2 AND r.audit_id > ?3))
                         ORDER BY r.created_at_ms ASC, r.audit_id ASC
                         LIMIT ?4"
                    ))
                    .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?;
                let mut rows = stmt
                    .query(rusqlite::params![
                        task_id,
                        created_at_ms,
                        audit_id,
                        i64::from(limit)
                    ])
                    .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?;
                while let Some(row) = rows
                    .next()
                    .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?
                {
                    out.push(
                        row_to_harvest_bundle(row)
                            .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?,
                    );
                }
            }
            None => {
                let mut stmt = conn
                    .prepare(&format!(
                        "{HARVEST_BUNDLE_SELECT}
                         WHERE r.task_id=?1
                         ORDER BY r.created_at_ms ASC, r.audit_id ASC
                         LIMIT ?2"
                    ))
                    .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?;
                let mut rows = stmt
                    .query(rusqlite::params![task_id, i64::from(limit)])
                    .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?;
                while let Some(row) = rows
                    .next()
                    .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?
                {
                    out.push(
                        row_to_harvest_bundle(row)
                            .map_err(|e| HarvestAuditStoreError::Lookup(Box::new(e)))?,
                    );
                }
            }
        }
        Ok(out)
    }
}
