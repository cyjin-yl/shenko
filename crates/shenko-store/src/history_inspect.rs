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

/// 候选扫描窗口与预算参数。
#[derive(Clone, Copy, Debug)]
pub struct HistoryCandidatesQuery<'a> {
    pub branch: EntityId,
    pub from: i64,
    pub through: i64,
    pub start: Option<&'a str>,
    pub end: Option<&'a str>,
    pub limit: usize,
    pub scan_limit: usize,
}

/// 一页有界候选扫描结果。游标对应实际检查过的最后一条原始事件，而不是过滤后的命中数。
pub struct HistoryCandidatesPage {
    pub candidates: Vec<HistoryCandidate>,
    pub rows_scanned: usize,
    pub next_before_seq: Option<i64>,
}

pub struct StepNeighbors {
    pub previous: Option<EntityId>,
    pub next: Option<EntityId>,
    pub assistant_seq: Option<i64>,
}

/// Keyset page size for bounded index-range UUID prefix lookups.
pub(crate) const PREFIX_PAGE_SIZE: i64 = 64;
/// Maximum distinct index candidates probed in one prefix range before failing
/// closed (`PrefixTooBroad`) rather than risking a false `Unique` or `NotFound`.
pub(crate) const MAX_PREFIX_CANDIDATES: usize = 1024;

/// Result of resolving an 8–35 character canonical UUID prefix within a
/// branch-scoped, index-backed range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdPrefixMatch {
    Unique(EntityId),
    NotFound,
    Ambiguous(Vec<EntityId>),
    /// Prefix range exceeded the bounded probe budget without completing;
    /// callers fail closed and ask for a longer prefix.
    PrefixTooBroad { observed: Vec<EntityId> },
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

    /// 从当前分支往祖先翻页。内层子查询先按 seq 倒序 LIMIT 原始行，保证每页实际检查的
    /// 原始行数不超过 scan_limit，不受时间过滤未命中的影响；候选上限达到时也停止扫描。
    pub fn history_candidates(
        &self,
        query: HistoryCandidatesQuery<'_>,
    ) -> Result<HistoryCandidatesPage> {
        let HistoryCandidatesQuery { branch, from, through, start, end, limit, scan_limit } = query;
        let mut candidates = Vec::new();
        let mut rows_scanned = 0usize;
        let mut last_examined_seq = None;
        let mut stopped_early = false;
        if from <= through && limit > 0 && scan_limit > 0 {
            let conn = self.ledger.conn.lock();
            let segments = history_segments(&conn, branch, from, through)?;
            let lineage = branch_lineage(&conn, branch)?;
            let sql = format!(
                "SELECT ev.seq, s.data, s.created_at, coalesce(json_extract(e.data,'$.text'),''),
                    CASE WHEN e.event_type='assistant' AND json_valid(e.data) AND s.data IS NOT NULL
                          AND (?4 IS NULL OR julianday(s.created_at)>=julianday(?4))
                          AND (?5 IS NULL OR julianday(s.created_at)<=julianday(?5))
                          AND s.step_no<=?7 THEN 1 ELSE 0 END
                 FROM (
                     SELECT seq FROM session_events
                     WHERE session_id=?1 AND seq BETWEEN ?2 AND ?3
                     ORDER BY seq DESC LIMIT ?6
                 ) ev
                 JOIN session_events e ON e.session_id=?1 AND e.seq=ev.seq
                 LEFT JOIN subject_steps s ON s.step_id=CASE WHEN json_valid(e.data) THEN {EVENT_STEP} END
                     AND s.branch_id=e.session_id
                 ORDER BY ev.seq DESC"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            'segments: for (scope, seg_lo, mut seg_hi) in segments.into_iter().rev() {
                let upper_step = lineage
                    .iter()
                    .find(|s| s.branch_id == scope)
                    .and_then(|s| s.max_step_no)
                    .and_then(|max| i64::try_from(max).ok())
                    .unwrap_or(i64::MAX);
                while seg_hi >= seg_lo {
                    if candidates.len() >= limit || rows_scanned >= scan_limit {
                        stopped_early = true;
                        break 'segments;
                    }
                    let chunk = (scan_limit - rows_scanned).min(512) as i64;
                    let rows = stmt
                        .query_map(
                            params![scope.to_string(), seg_lo, seg_hi, start, end, chunk, upper_step],
                            |r| {
                                Ok((
                                    r.get::<_, i64>(0)?,
                                    r.get::<_, Option<String>>(1)?,
                                    r.get::<_, Option<String>>(2)?,
                                    r.get::<_, String>(3)?,
                                    r.get::<_, i64>(4)?,
                                ))
                            },
                        )?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    if rows.is_empty() {
                        break;
                    }
                    for (seq, data, created_at, text, keep) in &rows {
                        rows_scanned += 1;
                        last_examined_seq = Some(*seq);
                        seg_hi = seq - 1;
                        if *keep != 0 && candidates.len() < limit {
                            let (Some(raw_step), Some(created)) = (data, created_at) else {
                                continue;
                            };
                            candidates.push(HistoryCandidate {
                                step: serde_json::from_str(raw_step)?,
                                seq: *seq,
                                created_at: utc_timestamp(created)?,
                                text: text.clone(),
                            });
                        }
                        if candidates.len() >= limit || rows_scanned >= scan_limit {
                            stopped_early = true;
                            break 'segments;
                        }
                    }
                    if (rows.len() as i64) < chunk {
                        break;
                    }
                }
            }
        }
        Ok(HistoryCandidatesPage {
            candidates,
            rows_scanned,
            next_before_seq: if stopped_early { last_examined_seq } else { None },
        })
    }

    /// 步骤选中的原始输入。原始事件必须与链接的 raw_event_id 对应同一 session 的同一 seq，
    /// 且链接位置落在 branch 在 through 下的可见祖先前缀内（兼容分叉继承输入）。
    pub fn history_message_inputs(
        &self,
        branch: EntityId,
        step: EntityId,
        through: i64,
    ) -> Result<Vec<String>> {
        let conn = self.ledger.conn.lock();
        let lineage = branch_lineage(&conn, branch)?;
        let visible_step = conn
            .query_row(
                "SELECT branch_id,step_no FROM subject_steps WHERE step_id=?1",
                [step.to_string()],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)),
            )
            .optional()?
            .and_then(|(b, n)| b.parse::<EntityId>().ok().map(|b| (b, n)))
            .is_some_and(|(b, n)| {
                lineage
                    .iter()
                    .any(|s| s.branch_id == b && s.max_step_no.is_none_or(|max| n <= max))
            });
        if !visible_step {
            return Ok(Vec::new());
        }
        let segments = history_segments(&conn, branch, 0, through)?;
        let mut stmt = conn.prepare_cached(
            "SELECT i.session_id,i.seq,e.session_id,e.seq,e.data FROM subject_raw_inputs i
             JOIN session_events e ON e.event_id=i.raw_event_id
             WHERE i.step_id=?1 AND e.event_type='user' ORDER BY i.seq",
        )?;
        let rows = stmt
            .query_map([step.to_string()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::new();
        for (i_session, i_seq, e_session, e_seq, data) in rows {
            if i_session != e_session || i_seq != e_seq {
                continue;
            }
            let Ok(session) = i_session.parse::<EntityId>() else {
                continue;
            };
            if segments
                .iter()
                .any(|(scope, lo, hi)| *scope == session && i_seq >= *lo && i_seq <= *hi)
            {
                out.push(data);
            }
        }
        Ok(out)
    }

    /// 原始事件的真实 role（与 event_summary 的 role、history.query 的 roles 筛选同源），
    /// 以 source_event_id 和 raw_event_id 双键索引供 S0 输入查询。
    pub fn history_input_roles(
        &self,
        step: EntityId,
    ) -> Result<std::collections::HashMap<String, String>> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn.prepare_cached(
            "SELECT i.source_event_id,i.raw_event_id,e.role FROM subject_raw_inputs i
             JOIN session_events e ON e.event_id=i.raw_event_id WHERE i.step_id=?1",
        )?;
        let rows = stmt.query_map([step.to_string()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut map = std::collections::HashMap::new();
        for row in rows {
            let (source, raw, role) = row?;
            map.entry(source).or_insert_with(|| role.clone());
            map.entry(raw).or_insert(role);
        }
        Ok(map)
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
        let segments = history_segments(&conn, branch, 0, through)?;
        let segment_bounds = |b: EntityId| -> Option<(i64, i64)> {
            segments
                .iter()
                .find(|(sb, _, _)| *sb == b)
                .map(|(_, lo, hi)| (*lo, *hi))
        };
        let adjacent = |pos: u64| -> Result<Option<EntityId>> {
            let Some(seg) = lineage
                .iter()
                .rev()
                .find(|s| {
                    pos > s.cumulative_step_offset
                        && s.max_step_no.is_none_or(|max| pos - s.cumulative_step_offset <= max)
                })
            else {
                return Ok(None);
            };
            let Some((lo, hi)) = segment_bounds(seg.branch_id) else {
                return Ok(None);
            };
            // 前后相邻步骤同样必须在 through 的可见事件范围内已经落账，封存后新提交的步骤不出现。
            let sql = format!(
                "SELECT s.step_id FROM subject_steps s WHERE s.branch_id=?1 AND s.step_no=?2 AND s.state='committed'
                 AND EXISTS (SELECT 1 FROM session_events e WHERE e.session_id=?1 AND e.seq BETWEEN ?3 AND ?4
                     AND e.event_type='assistant' AND json_valid(e.data) AND {EVENT_STEP}=s.step_id) LIMIT 1"
            );
            let id: Option<String> = conn
                .query_row(
                    &sql,
                    params![seg.branch_id.to_string(), pos - seg.cumulative_step_offset, lo, hi],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(id.map(|s| s.parse()).transpose()?)
        };
        let previous = adjacent(current.saturating_sub(1))?;
        let next = adjacent(current.saturating_add(1))?;
        let segment = segments
            .iter()
            .find(|(b, _, _)| *b == scope)
            .map(|(b, lo, hi)| (*b, *lo, *hi));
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

    /// Resolve a canonical lowercase `step_id` prefix `[canonical, upper)` on
    /// `branch` (visible through `through`) using keyset-paginated primary-key
    /// B-tree range scans on `subject_steps`. Fails closed with
    /// [`IdPrefixMatch::PrefixTooBroad`] if the bounded probe budget is hit
    /// before the prefix range is exhausted.
    pub fn resolve_branch_step_id_prefix(
        &self,
        branch: EntityId,
        through: i64,
        canonical: &str,
        upper: &str,
    ) -> Result<IdPrefixMatch> {
        if through < 0 {
            return Ok(IdPrefixMatch::NotFound);
        }
        let mut cursor: Option<String> = None;
        let mut matches: Vec<EntityId> = Vec::new();
        let mut examined: usize = 0;
        loop {
            let (in_lineage, page_rows, next_cursor) = {
                let conn = self.ledger.conn.lock();
                let lineage = branch_lineage(&conn, branch)?;
                let mut stmt = if cursor.is_some() {
                    conn.prepare_cached(
                        "SELECT step_id, branch_id, step_no
                         FROM subject_steps
                         WHERE step_id > ?1 AND step_id < ?2
                         ORDER BY step_id
                         LIMIT ?3",
                    )?
                } else {
                    conn.prepare_cached(
                        "SELECT step_id, branch_id, step_no
                         FROM subject_steps
                         WHERE step_id >= ?1 AND step_id < ?2
                         ORDER BY step_id
                         LIMIT ?3",
                    )?
                };
                let bound = cursor.as_deref().unwrap_or(canonical);
                let mut rows = stmt.query(params![bound, upper, PREFIX_PAGE_SIZE])?;
                let mut in_lineage = Vec::new();
                let mut count = 0usize;
                let mut last_id: Option<String> = None;
                while let Some(row) = rows.next()? {
                    count += 1;
                    let raw_step: String = row.get(0)?;
                    let raw_branch: String = row.get(1)?;
                    let step_no: u64 = row.get(2)?;
                    last_id = Some(raw_step.clone());
                    let (Ok(step_id), Ok(scope)) =
                        (raw_step.parse::<EntityId>(), raw_branch.parse::<EntityId>())
                    else {
                        continue;
                    };
                    if lineage
                        .iter()
                        .any(|s| s.branch_id == scope && s.max_step_no.is_none_or(|max| step_no <= max))
                    {
                        in_lineage.push(step_id);
                    }
                }
                (in_lineage, count, last_id)
            };
            examined += page_rows;
            for candidate in in_lineage {
                if matches.contains(&candidate) {
                    continue;
                }
                if self.history_step_neighbors(branch, candidate, through)?.is_some() {
                    matches.push(candidate);
                    if matches.len() >= 2 {
                        return Ok(IdPrefixMatch::Ambiguous(matches));
                    }
                }
            }
            if (page_rows as i64) < PREFIX_PAGE_SIZE {
                break;
            }
            let Some(last_id) = next_cursor else {
                break;
            };
            if examined >= MAX_PREFIX_CANDIDATES {
                let conn = self.ledger.conn.lock();
                let has_more: bool = conn.query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM subject_steps
                         WHERE step_id > ?1 AND step_id < ?2
                         LIMIT 1
                     )",
                    params![&last_id, upper],
                    |row| row.get(0),
                )?;
                if has_more {
                    return Ok(IdPrefixMatch::PrefixTooBroad { observed: matches });
                }
                break;
            }
            cursor = Some(last_id);
        }
        Ok(match matches.as_slice() {
            [only] => IdPrefixMatch::Unique(*only),
            _ => IdPrefixMatch::NotFound,
        })
    }
}
