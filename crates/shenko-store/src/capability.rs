//! Durable capability gaps and version-bound plugin guides.

use anyhow::{Result, ensure};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use shenko_types::capability::{CapabilityGapRecord, CapabilityGapState, PluginGuideRecord};
use shenko_types::commit::CommitRef;
use shenko_types::ids::EntityId;
use shenko_types::object::Digest;

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS capability_gaps(
 gap_id TEXT PRIMARY KEY,
 agent_id TEXT NOT NULL,
 state TEXT NOT NULL,
 revision INTEGER NOT NULL,
 updated_seq INTEGER NOT NULL,
 data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS capability_gaps_agent_state
 ON capability_gaps(agent_id,state,updated_seq,gap_id);
CREATE TABLE IF NOT EXISTS plugin_guides(
 guide_id TEXT PRIMARY KEY,
 agent_id TEXT NOT NULL,
 plugin_kind TEXT NOT NULL,
 definition_version INTEGER NOT NULL,
 artifact_digest TEXT NOT NULL,
 revision INTEGER NOT NULL,
 updated_seq INTEGER NOT NULL,
 data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS plugin_guides_binding
 ON plugin_guides(agent_id,plugin_kind,definition_version,artifact_digest,updated_seq,guide_id);
"#;

fn storage_failure(error: &anyhow::Error) -> bool {
    error.is::<rusqlite::Error>()
        || error.is::<serde_json::Error>()
        || error
            .downcast_ref::<shenko_types::error::ShenkoError>()
            .is_some_and(|error| matches!(error, shenko_types::error::ShenkoError::Storage(_)))
}

fn encode<T: serde::Serialize>(value: &T) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

impl crate::Store {
    pub fn record_capability_gap(&self, gap: &CapabilityGapRecord) -> Result<()> {
        gap.validate().map_err(anyhow::Error::msg)?;
        let authority = self.reserve_authority()?;
        authority.with_mutation(
            &self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                authority.check(&tx, self.capabilities.incarnation, None)?;
                let seq = self.ledger.allocate_seq(&tx)?;
                tx.execute(
                    "INSERT INTO capability_gaps(gap_id,agent_id,state,revision,updated_seq,data) VALUES(?1,?2,?3,?4,?5,?6) \
                     ON CONFLICT(gap_id) DO UPDATE SET state=excluded.state,revision=excluded.revision,updated_seq=excluded.updated_seq,data=excluded.data \
                     WHERE capability_gaps.revision < excluded.revision OR (capability_gaps.revision = excluded.revision AND capability_gaps.data = excluded.data)",
                    params![
                        gap.gap_id.to_string(),
                        gap.agent_id.to_string(),
                        gap.state.as_str(),
                        gap.revision,
                        seq.0 as i64,
                        encode(gap)?
                    ],
                )?;
                ensure!(tx.changes() == 1, "capability gap revision changed before record");
                self.record_subject_commit(&tx, CommitRef::new(self.ledger.ledger_id(), seq), 2)?;
                tx.commit()?;
                Ok(())
            },
            storage_failure,
        )
    }

    pub fn get_capability_gap(&self, gap_id: EntityId) -> Result<Option<CapabilityGapRecord>> {
        let conn = self.ledger.conn.lock();
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM capability_gaps WHERE gap_id=?1",
                [gap_id.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        data.map(|data| serde_json::from_str(&data).map_err(Into::into))
            .transpose()
    }

    pub fn list_capability_gaps(
        &self,
        agent_id: EntityId,
        state: Option<CapabilityGapState>,
        limit: usize,
    ) -> Result<Vec<CapabilityGapRecord>> {
        let limit =
            i64::try_from(limit).map_err(|_| anyhow::anyhow!("capability gap limit too large"))?;
        let conn = self.ledger.conn.lock();
        let mut query = conn.prepare(
            "SELECT data FROM capability_gaps WHERE agent_id=?1 AND (?2 IS NULL OR state=?2) \
             ORDER BY updated_seq DESC,gap_id LIMIT ?3",
        )?;
        let rows = query.query_map(
            params![
                agent_id.to_string(),
                state.map(CapabilityGapState::as_str),
                limit
            ],
            |row| row.get::<_, String>(0),
        )?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub fn record_plugin_guide(&self, guide: &PluginGuideRecord) -> Result<()> {
        guide.validate().map_err(anyhow::Error::msg)?;
        let authority = self.reserve_authority()?;
        authority.with_mutation(
            &self.ledger,
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                authority.check(&tx, self.capabilities.incarnation, None)?;
                let seq = self.ledger.allocate_seq(&tx)?;
                tx.execute(
                    "INSERT INTO plugin_guides(guide_id,agent_id,plugin_kind,definition_version,artifact_digest,revision,updated_seq,data) VALUES(?1,?2,?3,?4,?5,?6,?7,?8) \
                     ON CONFLICT(guide_id) DO UPDATE SET plugin_kind=excluded.plugin_kind,definition_version=excluded.definition_version,artifact_digest=excluded.artifact_digest,revision=excluded.revision,updated_seq=excluded.updated_seq,data=excluded.data \
                     WHERE plugin_guides.revision < excluded.revision OR (plugin_guides.revision = excluded.revision AND plugin_guides.data = excluded.data)",
                    params![
                        guide.guide_id.to_string(),
                        guide.agent_id.to_string(),
                        guide.plugin_kind,
                        guide.definition_version,
                        guide.artifact_digest.0,
                        guide.revision,
                        seq.0 as i64,
                        encode(guide)?
                    ],
                )?;
                ensure!(tx.changes() == 1, "plugin guide revision changed before record");
                self.record_subject_commit(&tx, CommitRef::new(self.ledger.ledger_id(), seq), 2)?;
                tx.commit()?;
                Ok(())
            },
            storage_failure,
        )
    }

    pub fn list_plugin_guides(
        &self,
        agent_id: EntityId,
        plugin_kind: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PluginGuideRecord>> {
        let limit =
            i64::try_from(limit).map_err(|_| anyhow::anyhow!("plugin guide limit too large"))?;
        let conn = self.ledger.conn.lock();
        let mut query = conn.prepare(
            "SELECT data FROM plugin_guides WHERE agent_id=?1 AND (?2 IS NULL OR plugin_kind=?2) \
             ORDER BY updated_seq DESC,guide_id LIMIT ?3",
        )?;
        let rows = query.query_map(params![agent_id.to_string(), plugin_kind, limit], |row| {
            row.get::<_, String>(0)
        })?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub fn plugin_guide(
        &self,
        agent_id: EntityId,
        plugin_kind: &str,
        definition_version: u32,
        artifact_digest: &Digest,
    ) -> Result<Option<PluginGuideRecord>> {
        let conn = self.ledger.conn.lock();
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM plugin_guides WHERE agent_id=?1 AND plugin_kind=?2 AND definition_version=?3 AND artifact_digest=?4 \
                 ORDER BY revision DESC LIMIT 1",
                params![
                    agent_id.to_string(),
                    plugin_kind,
                    definition_version,
                    artifact_digest.0
                ],
                |row| row.get(0),
            )
            .optional()?;
        data.map(|data| serde_json::from_str(&data).map_err(Into::into))
            .transpose()
    }

    pub fn list_native_task_results(
        &self,
        agent_id: EntityId,
        limit: usize,
    ) -> Result<Vec<shenko_types::task::TaskResult>> {
        let limit =
            i64::try_from(limit).map_err(|_| anyhow::anyhow!("native result limit too large"))?;
        let conn = self.ledger.conn.lock();
        let mut query = conn.prepare(
            "SELECT r.data FROM task_results r JOIN tasks t ON t.task_id=r.task_id \
             WHERE r.agent_id=?1 ORDER BY r.commit_seq DESC,r.result_id LIMIT ?2",
        )?;
        let rows = query.query_map(params![agent_id.to_string(), limit], |row| {
            row.get::<_, String>(0)
        })?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }
}
