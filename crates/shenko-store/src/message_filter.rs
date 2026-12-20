//! Durable, plugin-owned external message filtering and independent health
//! observations (SPEC §13.8). Rules are data: the kernel only evaluates the
//! installed contract, quarantines matching originals without deleting them,
//! and keeps health facts outside the same filtered message lane.

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shenko_types::{
    error::ShenkoError,
    ids::EntityId,
    inbox::{FILTER_HEALTH_SOURCE, InboxEvent, InboxEventKind},
    object::ObjectRef,
};
use std::collections::BTreeMap;

use crate::store::Store;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS message_filter_rules(
 rule_id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, name TEXT NOT NULL,
 source_glob TEXT, sender_glob TEXT, contains TEXT, enabled INTEGER NOT NULL,
 decision_ref TEXT NOT NULL, created_seq INTEGER NOT NULL, updated_seq INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS message_filter_rules_agent
 ON message_filter_rules(agent_id,enabled,updated_seq,rule_id);
CREATE TABLE IF NOT EXISTS message_filter_events(
 event_id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, rule_id TEXT,
 state TEXT NOT NULL, evaluated_seq INTEGER NOT NULL, updated_seq INTEGER NOT NULL,
 released_seq INTEGER, reevaluate INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS message_filter_events_agent
 ON message_filter_events(agent_id,state,updated_seq,event_id);
CREATE INDEX IF NOT EXISTS message_filter_events_pending
 ON message_filter_events(agent_id,reevaluate,state);
"#;

const MAX_SCAN: usize = 256;
const MAX_SAMPLE_CHARS: usize = 512;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageFilterCandidate {
    pub name: String,
    pub source_glob: Option<String>,
    pub sender_glob: Option<String>,
    pub contains: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageFilterRule {
    pub rule_id: EntityId,
    pub agent_id: EntityId,
    pub name: String,
    pub source_glob: Option<String>,
    pub sender_glob: Option<String>,
    pub contains: Option<String>,
    pub enabled: bool,
    pub decision_ref: ObjectRef,
    pub created_seq: u64,
    pub updated_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageFilterMatch {
    pub event_id: EntityId,
    pub source: String,
    pub sender: Option<String>,
    pub text_preview: String,
    pub text_truncated: bool,
    pub rule_id: Option<EntityId>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageFilterHealth {
    pub schema_version: u32,
    pub agent_id: EntityId,
    pub active_rules: u64,
    pub total_messages: u64,
    pub evaluated_messages: u64,
    pub quarantined_messages: u64,
    pub coverage: f64,
    pub match_rate: f64,
    pub source_counts: BTreeMap<String, u64>,
    pub quarantined_source_counts: BTreeMap<String, u64>,
    pub recent_changes: Vec<MessageFilterRule>,
    pub samples: Vec<MessageFilterMatch>,
    pub anomalous: bool,
    pub reasons: Vec<String>,
}

fn storage(error: rusqlite::Error) -> ShenkoError {
    ShenkoError::storage(error.to_string())
}

fn validate_candidate(candidate: &MessageFilterCandidate) -> Result<(), ShenkoError> {
    if candidate.name.trim().is_empty() || candidate.name.len() > 128 {
        return Err(ShenkoError::conflict(
            "message filter name must be 1..128 bytes",
        ));
    }
    if candidate.source_glob.is_none()
        && candidate.sender_glob.is_none()
        && candidate.contains.is_none()
    {
        return Err(ShenkoError::conflict(
            "message filter needs at least one condition",
        ));
    }
    for value in [
        &candidate.source_glob,
        &candidate.sender_glob,
        &candidate.contains,
    ]
    .into_iter()
    .flatten()
    {
        if value.len() > 1024 {
            return Err(ShenkoError::conflict(
                "message filter condition exceeds 1024 bytes",
            ));
        }
    }
    Ok(())
}

/// Small deterministic glob matcher for plugin-authored source/sender rules.
/// `*` spans any number of characters and `?` spans one; everything else is
/// literal. No regex, network, or model call is hidden in rule evaluation.
fn glob_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t, mut star, mut retry) = (0usize, 0usize, None, 0usize);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            retry = t;
        } else if let Some(star) = star {
            p = star + 1;
            retry += 1;
            t = retry;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

fn event_parts(data: &str) -> (Option<String>, String) {
    let value: serde_json::Value = serde_json::from_str(data).unwrap_or(serde_json::Value::Null);
    let payload = value.get("payload").unwrap_or(&value);
    let sender = payload
        .pointer("/actor/platform_id")
        .or_else(|| payload.pointer("/actor/display_name"))
        .or_else(|| payload.get("sender"))
        .or_else(|| payload.get("from"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let text = payload
        .pointer("/content/text")
        .or_else(|| payload.get("text"))
        .or_else(|| payload.get("message"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_owned();
    (sender, text)
}

fn preview(text: &str) -> (String, bool) {
    let truncated = text.chars().count() > MAX_SAMPLE_CHARS;
    let preview = text.chars().take(MAX_SAMPLE_CHARS).collect();
    (preview, truncated)
}

fn candidate_matches(candidate: &MessageFilterCandidate, source: &str, data: &str) -> bool {
    if candidate
        .source_glob
        .as_ref()
        .is_some_and(|glob| !glob_matches(glob, source))
    {
        return false;
    }
    let (sender, text) = event_parts(data);
    if candidate.sender_glob.as_ref().is_some_and(|glob| {
        sender
            .as_deref()
            .is_none_or(|sender| !glob_matches(glob, sender))
    }) {
        return false;
    }
    if candidate
        .contains
        .as_ref()
        .is_some_and(|needle| !text.contains(needle))
    {
        return false;
    }
    true
}

fn rule_matches(rule: &MessageFilterRule, source: &str, data: &str) -> bool {
    candidate_matches(
        &MessageFilterCandidate {
            name: rule.name.clone(),
            source_glob: rule.source_glob.clone(),
            sender_glob: rule.sender_glob.clone(),
            contains: rule.contains.clone(),
        },
        source,
        data,
    )
}

fn read_rules_tx(
    tx: &Transaction<'_>,
    agent_id: EntityId,
    active_only: bool,
) -> Result<Vec<MessageFilterRule>, ShenkoError> {
    let sql = if active_only {
        "SELECT rule_id,agent_id,name,source_glob,sender_glob,contains,enabled,decision_ref,created_seq,updated_seq
         FROM message_filter_rules WHERE agent_id=?1 AND enabled=1 ORDER BY updated_seq,rule_id"
    } else {
        "SELECT rule_id,agent_id,name,source_glob,sender_glob,contains,enabled,decision_ref,created_seq,updated_seq
         FROM message_filter_rules WHERE agent_id=?1 ORDER BY updated_seq DESC,rule_id DESC"
    };
    let mut stmt = tx.prepare_cached(sql).map_err(storage)?;
    let rows = stmt
        .query_map(params![agent_id.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, bool>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, i64>(9)?,
            ))
        })
        .map_err(storage)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage)?;
    rows.into_iter()
        .map(
            |(id, agent, name, source, sender, contains, enabled, decision, created, updated)| {
                Ok(MessageFilterRule {
                    rule_id: id
                        .parse::<EntityId>()
                        .map_err(|error| ShenkoError::storage(error.to_string()))?,
                    agent_id: agent
                        .parse::<EntityId>()
                        .map_err(|error| ShenkoError::storage(error.to_string()))?,
                    name,
                    source_glob: source,
                    sender_glob: sender,
                    contains,
                    enabled,
                    decision_ref: serde_json::from_str(&decision)?,
                    created_seq: created as u64,
                    updated_seq: updated as u64,
                })
            },
        )
        .collect()
}

impl Store {
    pub fn message_filter_rules(
        &self,
        agent_id: EntityId,
    ) -> Result<Vec<MessageFilterRule>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let tx = conn.unchecked_transaction().map_err(storage)?;
        let rules = read_rules_tx(&tx, agent_id, false)?;
        tx.commit().map_err(storage)?;
        Ok(rules)
    }

    /// Dry-run a candidate against a bounded recent inbound sample. Nothing is
    /// persisted and no original is acknowledged or hidden.
    pub fn preview_message_filter(
        &self,
        agent_id: EntityId,
        candidate: &MessageFilterCandidate,
        limit: usize,
    ) -> Result<Vec<MessageFilterMatch>, ShenkoError> {
        validate_candidate(candidate)?;
        if limit == 0 || limit > 64 {
            return Err(ShenkoError::conflict(
                "message filter preview limit must be 1..64",
            ));
        }
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT event_id,source,data FROM inbox_events
             WHERE agent_id=?1 AND kind IN ('message','media_priority') AND consumed=0
             ORDER BY rowid DESC LIMIT ?2",
            )
            .map_err(storage)?;
        let rows = stmt
            .query_map(params![agent_id.to_string(), MAX_SCAN as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .map_err(storage)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage)?;
        let mut matches = Vec::new();
        for (event_id, source, data) in rows {
            if !candidate_matches(candidate, &source, &data) {
                continue;
            }
            let (sender, text) = event_parts(&data);
            let (text_preview, text_truncated) = preview(&text);
            matches.push(MessageFilterMatch {
                event_id: event_id
                    .parse::<EntityId>()
                    .map_err(|error| ShenkoError::storage(error.to_string()))?,
                source,
                sender,
                text_preview,
                text_truncated,
                rule_id: None,
            });
            if matches.len() == limit {
                break;
            }
        }
        Ok(matches)
    }

    pub fn upsert_message_filter_rule(
        &self,
        agent_id: EntityId,
        rule_id: EntityId,
        candidate: &MessageFilterCandidate,
        decision_ref: &ObjectRef,
    ) -> Result<MessageFilterRule, ShenkoError> {
        validate_candidate(candidate)?;
        if rule_id == EntityId::nil() {
            return Err(ShenkoError::conflict(
                "message filter rule needs an identity",
            ));
        }
        self.ledger.with_mutation(
            || -> anyhow::Result<()> {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let existing: Option<String> = tx.query_row(
                    "SELECT agent_id FROM message_filter_rules WHERE rule_id=?1",
                    params![rule_id.to_string()], |row| row.get(0),
                ).optional()?;
                if let Some(existing) = existing {
                    anyhow::ensure!(existing == agent_id.to_string(), "message filter rule belongs to another subject");
                }
                let seq = self.ledger.allocate_seq(&tx)?;
                tx.execute(
                    "INSERT INTO message_filter_rules
                     (rule_id,agent_id,name,source_glob,sender_glob,contains,enabled,decision_ref,created_seq,updated_seq)
                     VALUES(?1,?2,?3,?4,?5,?6,1,?7,?8,?8)
                     ON CONFLICT(rule_id) DO UPDATE SET name=excluded.name,source_glob=excluded.source_glob,
                       sender_glob=excluded.sender_glob,contains=excluded.contains,enabled=1,
                       decision_ref=excluded.decision_ref,updated_seq=excluded.updated_seq",
                    params![
                        rule_id.to_string(), agent_id.to_string(), candidate.name,
                        candidate.source_glob, candidate.sender_glob, candidate.contains,
                        serde_json::to_string(decision_ref)?, seq.0 as i64,
                    ],
                )?;
                // Previously evaluated non-matches must be reconsidered under
                // the new rule. Quarantined originals stay quarantined until
                // the rule is disabled or the subject explicitly releases them.
                tx.execute(
                    "UPDATE message_filter_events SET reevaluate=1,updated_seq=?2
                     WHERE agent_id=?1 AND state='evaluated' AND rule_id IS NULL",
                    params![agent_id.to_string(), seq.0 as i64],
                )?;
                self.ledger.record_commit(&tx, seq, 1)?;
                tx.commit()?;
                Ok(())
            },
            |error| error.is::<rusqlite::Error>() || error.is::<serde_json::Error>(),
        )
        .map_err(|error| ShenkoError::storage(format!("{error:#}")))?;
        self.message_filter_rules(agent_id)?
            .into_iter()
            .find(|rule| rule.rule_id == rule_id)
            .ok_or_else(|| ShenkoError::not_found("message filter rule after write"))
    }

    pub fn disable_message_filter_rule(
        &self,
        agent_id: EntityId,
        rule_id: EntityId,
    ) -> Result<bool, ShenkoError> {
        self.ledger.with_mutation(
            || -> anyhow::Result<bool> {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let seq = self.ledger.allocate_seq(&tx)?;
                let changed = tx.execute(
                    "UPDATE message_filter_rules SET enabled=0,updated_seq=?2 WHERE agent_id=?1 AND rule_id=?3 AND enabled=1",
                    params![agent_id.to_string(), seq.0 as i64, rule_id.to_string()],
                )?;
                if changed == 0 { return Ok(false); }
                tx.execute(
                    "UPDATE message_filter_events SET state='released',rule_id=NULL,released_seq=?2,updated_seq=?2,reevaluate=0
                     WHERE agent_id=?1 AND rule_id=?3 AND state='quarantined'",
                    params![agent_id.to_string(), seq.0 as i64, rule_id.to_string()],
                )?;
                self.ledger.record_commit(&tx, seq, 1)?;
                tx.commit()?;
                Ok(true)
            },
            |error| error.is::<rusqlite::Error>(),
        )
        .map_err(|error| ShenkoError::storage(format!("{error:#}")))
    }

    pub fn release_message_filter_events(
        &self,
        agent_id: EntityId,
        event_ids: &[EntityId],
    ) -> Result<usize, ShenkoError> {
        if event_ids.is_empty() {
            return Ok(0);
        }
        if event_ids.len() > MAX_SCAN {
            return Err(ShenkoError::conflict(
                "message filter release batch is too large",
            ));
        }
        self.ledger.with_mutation(
            || -> anyhow::Result<usize> {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let seq = self.ledger.allocate_seq(&tx)?;
                let placeholders = std::iter::repeat_n("?", event_ids.len()).collect::<Vec<_>>().join(",");
                let mut values: Vec<rusqlite::types::Value> = vec![
                    agent_id.to_string().into(), (seq.0 as i64).into(),
                ];
                values.extend(event_ids.iter().map(|id| id.to_string().into()));
                let changed = tx.execute(
                    &format!("UPDATE message_filter_events SET state='released',rule_id=NULL,released_seq=?2,updated_seq=?2,reevaluate=0
                              WHERE agent_id=?1 AND state='quarantined' AND event_id IN ({placeholders})"),
                    rusqlite::params_from_iter(values),
                )?;
                if changed > 0 { self.ledger.record_commit(&tx, seq, changed)?; }
                tx.commit()?;
                Ok(changed)
            },
            |error| error.is::<rusqlite::Error>(),
        )
        .map_err(|error| ShenkoError::storage(format!("{error:#}")))
    }

    /// Evaluate installed rules over a bounded batch of never-evaluated or
    /// explicitly re-evaluated originals. The original inbox row is never
    /// changed; the evaluation row is the durable quarantine/replay fact.
    pub fn apply_message_filters(&self, agent_id: EntityId) -> Result<usize, ShenkoError> {
        let active: bool = self
            .ledger
            .conn
            .lock()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM message_filter_rules WHERE agent_id=?1 AND enabled=1)",
                params![agent_id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if !active {
            return Ok(0);
        }
        self.ledger.with_mutation(
            || -> anyhow::Result<usize> {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let rules = read_rules_tx(&tx, agent_id, true)?;
                if rules.is_empty() { return Ok(0); }
                let mut stmt = tx.prepare_cached(
                    "SELECT i.event_id,i.source,i.data FROM inbox_events i
                     LEFT JOIN message_filter_events f ON f.event_id=i.event_id AND f.agent_id=i.agent_id
                     WHERE i.agent_id=?1 AND i.kind IN ('message','media_priority') AND i.consumed=0
                       AND (f.event_id IS NULL OR f.reevaluate=1)
                       AND NOT EXISTS (SELECT 1 FROM inbox_unwired_channel_archives u
                                       WHERE u.agent_id=i.agent_id AND u.event_id=i.event_id
                                         AND u.state='archived')
                       AND NOT EXISTS (SELECT 1 FROM web_input_withdrawals w
                                       WHERE w.agent_id=i.agent_id AND w.event_id=i.event_id
                                         AND w.result='\"withdrawn_before_presentation\"')
                     ORDER BY i.rowid LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![agent_id.to_string(), MAX_SCAN as i64], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
                })?.collect::<rusqlite::Result<Vec<_>>>()?;
                drop(stmt);
                if rows.is_empty() { return Ok(0); }
                let seq = self.ledger.allocate_seq(&tx)?;
                for (event_id, source, data) in &rows {
                    let rule = rules.iter().find(|rule| rule_matches(rule, source, data));
                    let (state, rule_id) = match rule {
                        Some(rule) => ("quarantined", Some(rule.rule_id.to_string())),
                        None => ("evaluated", None),
                    };
                    tx.execute(
                        "INSERT INTO message_filter_events
                         (event_id,agent_id,rule_id,state,evaluated_seq,updated_seq,released_seq,reevaluate)
                         VALUES(?1,?2,?3,?4,?5,?5,NULL,0)
                         ON CONFLICT(event_id) DO UPDATE SET rule_id=excluded.rule_id,state=excluded.state,
                           evaluated_seq=excluded.evaluated_seq,updated_seq=excluded.updated_seq,
                           released_seq=NULL,reevaluate=0",
                        params![event_id, agent_id.to_string(), rule_id, state, seq.0 as i64],
                    )?;
                }
                self.ledger.record_commit(&tx, seq, rows.len())?;
                tx.commit()?;
                Ok(rows.len())
            },
            |error| error.is::<rusqlite::Error>() || error.is::<serde_json::Error>(),
        )
        .map_err(|error| ShenkoError::storage(format!("{error:#}")))
    }

    pub fn message_filter_health(
        &self,
        agent_id: EntityId,
        sample_limit: usize,
    ) -> Result<MessageFilterHealth, ShenkoError> {
        if sample_limit == 0 || sample_limit > 32 {
            return Err(ShenkoError::conflict(
                "message filter health sample limit must be 1..32",
            ));
        }
        let conn = self.ledger.conn.lock();
        let tx = conn.unchecked_transaction().map_err(storage)?;
        let rules = read_rules_tx(&tx, agent_id, false)?;
        let active_rules = rules.iter().filter(|rule| rule.enabled).count() as u64;
        let total_messages: i64 = tx.query_row(
            "SELECT COUNT(*) FROM inbox_events WHERE agent_id=?1 AND kind IN ('message','media_priority')",
            params![agent_id.to_string()], |row| row.get(0),
        ).map_err(storage)?;
        let evaluated_messages: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM message_filter_events WHERE agent_id=?1",
                params![agent_id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage)?;
        let quarantined_messages: i64 = tx.query_row(
            "SELECT COUNT(*) FROM message_filter_events WHERE agent_id=?1 AND state='quarantined'",
            params![agent_id.to_string()], |row| row.get(0),
        ).map_err(storage)?;
        let mut source_stmt = tx.prepare_cached(
            "SELECT source,COUNT(*) FROM inbox_events WHERE agent_id=?1 AND kind IN ('message','media_priority') GROUP BY source",
        ).map_err(storage)?;
        let source_counts: BTreeMap<String, u64> = source_stmt
            .query_map(params![agent_id.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
            })
            .map_err(storage)?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()
            .map_err(storage)?;
        let mut quarantined_stmt = tx.prepare_cached(
            "SELECT i.source,COUNT(*) FROM message_filter_events f JOIN inbox_events i ON i.event_id=f.event_id
             WHERE f.agent_id=?1 AND f.state='quarantined' GROUP BY i.source",
        ).map_err(storage)?;
        let quarantined_source_counts: BTreeMap<String, u64> = quarantined_stmt
            .query_map(params![agent_id.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
            })
            .map_err(storage)?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()
            .map_err(storage)?;
        let mut sample_stmt = tx.prepare_cached(
            "SELECT i.event_id,i.source,i.data,f.rule_id FROM message_filter_events f
             JOIN inbox_events i ON i.event_id=f.event_id
             WHERE f.agent_id=?1 AND f.state='quarantined' ORDER BY f.updated_seq DESC,f.event_id LIMIT ?2",
        ).map_err(storage)?;
        let sample_rows = sample_stmt
            .query_map(params![agent_id.to_string(), sample_limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(storage)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage)?;
        let mut samples = Vec::new();
        for (event_id, source, data, rule_id) in sample_rows {
            let (sender, text) = event_parts(&data);
            let (text_preview, text_truncated) = preview(&text);
            samples.push(MessageFilterMatch {
                event_id: event_id
                    .parse::<EntityId>()
                    .map_err(|error| ShenkoError::storage(error.to_string()))?,
                source,
                sender,
                text_preview,
                text_truncated,
                rule_id: rule_id
                    .map(|id| id.parse::<EntityId>())
                    .transpose()
                    .map_err(|error| ShenkoError::storage(error.to_string()))?,
            });
        }
        let coverage = if total_messages == 0 {
            1.0
        } else {
            evaluated_messages as f64 / total_messages as f64
        };
        let match_rate = if evaluated_messages == 0 {
            0.0
        } else {
            quarantined_messages as f64 / evaluated_messages as f64
        };
        let mut reasons = Vec::new();
        if active_rules > 0 && evaluated_messages >= 10 && match_rate >= 0.99 {
            reasons.push("at least 99% of evaluated messages matched an active filter".into());
        }
        if total_messages > 0 && quarantined_messages == total_messages && !source_counts.is_empty()
        {
            reasons.push("every observed ingress source is currently quarantined".into());
        }
        let recent_changes = rules.into_iter().take(8).collect();
        drop(sample_stmt);
        drop(quarantined_stmt);
        drop(source_stmt);
        tx.commit().map_err(storage)?;
        Ok(MessageFilterHealth {
            schema_version: 1,
            agent_id,
            active_rules,
            total_messages: total_messages as u64,
            evaluated_messages: evaluated_messages as u64,
            quarantined_messages: quarantined_messages as u64,
            coverage,
            match_rate,
            source_counts,
            quarantined_source_counts,
            recent_changes,
            samples,
            anomalous: !reasons.is_empty(),
            reasons,
        })
    }

    /// Publish an anomalous health report on the internal control lane. It is
    /// deliberately a `system_event`, so the external message rules that may
    /// have caused the anomaly cannot swallow the evidence about themselves.
    pub fn emit_message_filter_health(
        &self,
        health: &MessageFilterHealth,
    ) -> Result<bool, ShenkoError> {
        if !health.anomalous {
            return Ok(false);
        }
        let latest = health
            .recent_changes
            .first()
            .map(|rule| rule.updated_seq)
            .unwrap_or(0);
        let event_id = EntityId::derived(
            "subject-filter-health/v1",
            format!(
                "{}:{}:{}:{}",
                health.agent_id, health.evaluated_messages, health.quarantined_messages, latest
            )
            .as_bytes(),
        );
        if self
            .inbox_event_original(health.agent_id, event_id)?
            .is_some()
        {
            return Ok(false);
        }
        let event = InboxEvent {
            event_id,
            kind: InboxEventKind::SystemEvent,
            payload: serde_json::json!({
                "schema_version": 1,
                "kind": "filter.health",
                "report": health,
            }),
            created_at: chrono::Utc::now(),
            source: FILTER_HEALTH_SOURCE.to_string(),
        };
        self.retain_inbox_event(health.agent_id, &event)?;
        Ok(true)
    }
}
