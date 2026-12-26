//! 只在账本锁内取索引行。调用方在锁外验证和解码回执。
use crate::{
    Store, StoredSessionEvent,
    subject_branches::{branch_lineage, history_segments},
    trajectory::utc_timestamp,
};
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use shenko_types::{ids::EntityId, subject::SubjectStep};

// 旧的 assistant 信封可能仅携带 request_id。只通过账本的尝试记录回到步骤。
const EVENT_STEP: &str = "coalesce(json_extract(e.data,'$.step_id'),
    json_extract(e.data,'$.native_exchange.step_id'),
    (SELECT step_id FROM subject_request_attempts WHERE request_id=json_extract(e.data,'$.request_id')))";

pub struct HistoryCandidate {
    pub step: SubjectStep,
    pub seq: i64,
    pub created_at: String,
    pub text: String,
}

pub struct StepNeighbors {
    pub previous: Option<EntityId>,
    pub next: Option<EntityId>,
    pub assistant_seq: Option<i64>,
}

impl Store {
    /// 原始消息可被多次选入，事件链接指向可见历史中首次处理它的步骤。
    pub fn history_coordinates(
        &self,
        branch: EntityId,
        event: &StoredSessionEvent,
    ) -> Result<(String, Option<EntityId>)> {
        let conn = self.ledger.conn.lock();
        let (at, id): (String, Option<String>) = conn.query_row(
            &format!(
                "SELECT created_at, CASE WHEN json_valid(e.data) THEN {EVENT_STEP} END
                      FROM session_events e WHERE event_id=?1 AND session_id=?2"
            ),
            params![event.event_id.to_string(), event.session_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let mut step = id.and_then(|s| s.parse().ok());
        if step.is_none() && event.event_type == "user" {
            for segment in branch_lineage(&conn, branch)? {
                let found: Option<String> = conn.query_row(
                    "SELECT s.step_id FROM subject_raw_inputs i JOIN subject_steps s ON s.step_id=i.step_id
                     WHERE i.raw_event_id=?1 AND s.branch_id=?2 AND s.step_no<=?3 ORDER BY s.step_no LIMIT 1",
                    params![event.event_id.to_string(), segment.branch_id.to_string(), segment.max_step_no.unwrap_or(i64::MAX as u64)],
                    |r| r.get(0),
                ).optional()?;
                if let Some(id) = found {
                    step = Some(id.parse()?);
                    break;
                }
            }
        }
        Ok((utc_timestamp(&at)?, step))
    }

    /// 以 assistant 事件的真实 seq 翻页。只解析步骤记录中的引用，不信任事件中附带的 CAS 指针。
    pub fn history_candidates(
        &self,
        branch: EntityId,
        from: i64,
        through: i64,
        start: Option<&str>,
        end: Option<&str>,
        limit: usize,
    ) -> Result<Vec<HistoryCandidate>> {
        let (segments, lineage) = {
            let conn = self.ledger.conn.lock();
            (
                history_segments(&conn, branch, from, through)?,
                branch_lineage(&conn, branch)?,
            )
        };
        let sql = format!("SELECT e.seq,s.data,s.created_at,coalesce(json_extract(e.data,'$.text'),'')
            FROM session_events e CROSS JOIN subject_steps s ON s.step_id={EVENT_STEP} AND s.branch_id=e.session_id
            WHERE e.session_id=?1 AND e.seq BETWEEN ?2 AND ?3 AND e.event_type='assistant' AND json_valid(e.data)
            AND (?4 IS NULL OR julianday(s.created_at)>=julianday(?4)) AND (?5 IS NULL OR julianday(s.created_at)<=julianday(?5))
            AND s.step_no<=?6 ORDER BY e.seq DESC LIMIT ?7");
        let mut rows = Vec::new();
        for (scope, lo, mut hi) in segments.into_iter().rev() {
            let Some(segment) = lineage.iter().find(|s| s.branch_id == scope) else {
                continue;
            };
            let upper = segment.max_step_no.unwrap_or(i64::MAX as u64);
            // 即使时间窗没有命中，每次持锁也只检查一小段原始事件。
            while hi >= lo && rows.len() < limit.min(32) {
                let lower = lo.max(hi - 511);
                let conn = self.ledger.conn.lock();
                let mut stmt = conn.prepare_cached(&sql)?;
                let page = stmt.query_map(
                    params![
                        scope.to_string(),
                        lower,
                        hi,
                        start,
                        end,
                        upper,
                        limit.min(32) - rows.len()
                    ],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                        ))
                    },
                )?;
                for row in page {
                    rows.push(row?);
                }
                hi = lower - 1;
            }
        }
        rows.into_iter()
            .map(|(seq, data, created_at, text)| {
                Ok(HistoryCandidate {
                    step: serde_json::from_str(&data)?,
                    seq,
                    created_at: utc_timestamp(&created_at)?,
                    text,
                })
            })
            .collect()
    }

    pub fn history_message_inputs(&self, step: EntityId) -> Result<Vec<String>> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT e.data FROM subject_raw_inputs i JOIN session_events e ON e.event_id=i.raw_event_id AND e.session_id=i.session_id
             JOIN subject_steps s ON s.step_id=i.step_id AND s.branch_id=i.session_id
             WHERE i.step_id=?1 AND e.event_type='user' ORDER BY i.seq",
        )?;
        Ok(stmt
            .query_map([step.to_string()], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// 在每个分叉点同时限制祖先的步骤和事件，不能越过冻结的父分支前缀。
    pub fn history_step_neighbors(
        &self,
        branch: EntityId,
        id: EntityId,
        through: i64,
    ) -> Result<Option<StepNeighbors>> {
        let conn = self.ledger.conn.lock();
        let Some((scope, n)) = conn
            .query_row(
                "SELECT branch_id,step_no FROM subject_steps WHERE step_id=?1",
                [id.to_string()],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let scope: EntityId = scope.parse()?;
        let lineage = branch_lineage(&conn, branch)?;
        let Some(segment) = lineage
            .iter()
            .find(|s| s.branch_id == scope && s.max_step_no.is_none_or(|max| n <= max))
        else {
            return Ok(None);
        };
        let current = segment.cumulative_step_offset + n;
        let adjacent = |pos: u64| -> Result<Option<EntityId>> {
            let Some(seg) = lineage
                .iter()
                .rev()
                .find(|s| pos > s.cumulative_step_offset)
            else {
                return Ok(None);
            };
            let id: Option<String> = conn.query_row(
                "SELECT step_id FROM subject_steps WHERE branch_id=?1 AND step_no=?2 AND state='committed'",
                params![seg.branch_id.to_string(), pos-seg.cumulative_step_offset], |row|row.get(0),
            ).optional()?;
            Ok(id.map(|s| s.parse()).transpose()?)
        };
        let previous = adjacent(current.saturating_sub(1))?;
        let next = adjacent(current.saturating_add(1))?;
        let segment = history_segments(&conn, branch, 0, through)?
            .into_iter()
            .find(|(b, _, _)| *b == scope);
        drop(conn);
        let Some((_, lo, mut hi)) = segment else {
            return Ok(None);
        };
        let sql = format!("SELECT seq FROM session_events e WHERE session_id=?1 AND seq BETWEEN ?2 AND ?3
            AND event_type='assistant' AND json_valid(e.data) AND {EVENT_STEP}=?4 ORDER BY seq DESC LIMIT 1");
        while hi >= lo {
            let lower = lo.max(hi - 511);
            let assistant_seq = self
                .ledger
                .conn
                .lock()
                .query_row(
                    &sql,
                    params![scope.to_string(), lower, hi, id.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            if assistant_seq.is_some() {
                return Ok(Some(StepNeighbors {
                    previous,
                    next,
                    assistant_seq,
                }));
            }
            hi = lower - 1;
        }
        Ok(None)
    }
}
