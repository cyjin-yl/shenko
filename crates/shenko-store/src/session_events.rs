//! Read-only access to committed raw session events.
//! Writes stay on the ledger commit path; this adds no schema or writer.
use rusqlite::{OptionalExtension, Row, params};

use shenko_types::error::ShenkoError;
use shenko_types::ids::EntityId;

use crate::store::Store;

/// One committed `session_events` row, exactly as stored.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoredSessionEvent {
    pub event_id: EntityId,
    pub session_id: EntityId,
    pub seq: i64,
    pub event_type: String,
    pub role: String,
    pub data: String,
}

/// 原始历史单条回读与原生任务交付共用同一个响应边界。
pub const HISTORY_NORMALIZED_BYTES: usize = 480 * 1024;

impl StoredSessionEvent {
    pub fn event_ref(&self) -> String {
        format!("session:{}/event:{}/seq:{}", self.session_id, self.event_id, self.seq)
    }

    pub fn read_response(&self) -> serde_json::Value {
        serde_json::json!({
            "schema_version": 1, "status": "ok", "op": "read",
            "event": {
                "event_ref": self.event_ref(), "event_id": self.event_id,
                "session_id": self.session_id, "seq": self.seq, "event_type": self.event_type,
                "role": self.role, "data": self.data,
            }
        })
    }

    pub fn readable_in_full(&self) -> bool {
        // 短行不必再次构造大对象。三个自由字符串每字节最多转义为六字节，
        // 剩余固定字段只有键、两个 UUID、序号和对应的 event_ref。
        let variable = self.data.len() + self.event_type.len() + self.role.len();
        variable <= (HISTORY_NORMALIZED_BYTES - 512) / 6
            || (variable <= HISTORY_NORMALIZED_BYTES && serde_json::to_vec(&self.read_response())
                .is_ok_and(|bytes| bytes.len() <= HISTORY_NORMALIZED_BYTES))
    }
}

/// One immutable raw-session descriptor. `started_at` is source time when
/// known; an empty value denotes an imported source whose time is unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRawSession {
    pub session_id: EntityId,
    pub agent_id: EntityId,
    pub started_at: String,
    pub data: String,
}

/// Bounded chronological read parameters over one raw session.
///
/// Empty type/role filters mean all values. The JSON1 predicates keep filter
/// values as data; neither a query nor a role can become SQL syntax.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionEventFilter {
    pub from_seq: i64,
    pub to_seq: i64,
    pub limit: usize,
    pub event_types: Vec<String>,
    pub roles: Vec<String>,
}

impl Default for SessionEventFilter {
    fn default() -> Self {
        Self {
            from_seq: 0,
            to_seq: i64::MAX,
            limit: 20,
            event_types: vec![],
            roles: vec![],
        }
    }
}

pub(crate) const COLUMNS: &str = "event_id, session_id, seq, event_type, role, data";
const ALIASED_COLUMNS: &str = "e.event_id, e.session_id, e.seq, e.event_type, e.role, e.data";

pub(crate) fn row(r: &Row<'_>) -> rusqlite::Result<(String, String, i64, String, String, String)> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
    ))
}

pub(crate) fn parse_row(
    (event_id, session_id, seq, event_type, role, data): (
        String,
        String,
        i64,
        String,
        String,
        String,
    ),
) -> Result<StoredSessionEvent, ShenkoError> {
    let id = |s: &str| {
        s.parse::<EntityId>()
            .map_err(|e| ShenkoError::storage(format!("bad id {s}: {e}")))
    };
    Ok(StoredSessionEvent {
        event_id: id(&event_id)?,
        session_id: id(&session_id)?,
        seq,
        event_type,
        role,
        data,
    })
}

impl Store {
    /// Page raw-session descriptors without interpreting a provider's data.
    /// The stable UUID cursor is a listing coordinate, not temporal order.
    pub fn raw_sessions_for_agent(
        &self,
        agent_id: EntityId,
        after: Option<EntityId>,
        limit: usize,
    ) -> Result<Vec<StoredRawSession>, ShenkoError> {
        let limit = i64::try_from(limit)
            .map_err(|_| ShenkoError::other("session limit exceeds SQLite INTEGER"))?;
        let conn = self.ledger.conn.lock();
        // A nullable-cursor OR prevents the composite index from seeking to
        // session_id: repeated pages would rescan the already-read prefix.
        // Keep both shapes explicit, including an unbounded first page.
        let sql = if after.is_some() {
            "SELECT session_id, agent_id, started_at, data FROM raw_sessions
             WHERE agent_id = ?1 AND session_id > ?2
             ORDER BY session_id LIMIT ?3"
        } else {
            "SELECT session_id, agent_id, started_at, data FROM raw_sessions
             WHERE agent_id = ?1 ORDER BY session_id LIMIT ?3"
        };
        let mut stmt = conn.prepare_cached(sql)
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        let rows = stmt.query_map(params![agent_id.to_string(), after.map(|id| id.to_string()), limit], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
        }).map_err(|e| ShenkoError::storage(e.to_string()))?
            .collect::<rusqlite::Result<Vec<_>>>().map_err(|e| ShenkoError::storage(e.to_string()))?;
        rows.into_iter().map(|(session_id, agent_id, started_at, data)| Ok(StoredRawSession {
            session_id: session_id.parse().map_err(|e| ShenkoError::storage(format!("bad session id: {e}")))?,
            agent_id: agent_id.parse().map_err(|e| ShenkoError::storage(format!("bad agent id: {e}")))?,
            started_at,
            data,
        })).collect()
    }

    pub fn raw_session(&self, session_id: EntityId) -> Result<Option<StoredRawSession>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        conn.query_row(
            "SELECT agent_id, started_at, data FROM raw_sessions WHERE session_id = ?1",
            params![session_id.to_string()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
        ).optional().map_err(|e| ShenkoError::storage(e.to_string()))?
            .map(|(agent, started_at, data)| Ok(StoredRawSession {
                session_id,
                agent_id: agent.parse().map_err(|e| ShenkoError::storage(format!("bad agent id: {e}")))?,
                started_at,
                data,
            })).transpose()
    }

    /// Events of `session_id` with `from <= seq <= to`, in seq order.
    pub fn session_events_range(
        &self,
        session_id: EntityId,
        from: i64,
        to: i64,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare_cached(&format!(
                "SELECT {COLUMNS} FROM session_events
                 WHERE session_id = ?1 AND seq BETWEEN ?2 AND ?3 ORDER BY seq"
            ))
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![session_id.to_string(), from, to], row)
            .map_err(|e| ShenkoError::storage(e.to_string()))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        drop(stmt);
        drop(conn);
        rows.into_iter().map(parse_row).collect()
    }

    pub fn session_event(
        &self,
        event_id: EntityId,
    ) -> Result<Option<StoredSessionEvent>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let found = conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM session_events WHERE event_id = ?1"),
                params![event_id.to_string()],
                row,
            )
            .optional()
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        drop(conn);
        found.map(parse_row).transpose()
    }

    /// Highest committed seq of `session_id`, if any.
    pub fn session_leaf_seq(&self, session_id: EntityId) -> Result<Option<i64>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        conn.query_row(
            "SELECT MAX(seq) FROM session_events WHERE session_id = ?1",
            params![session_id.to_string()],
            |r| r.get(0),
        )
        .map_err(|e| ShenkoError::storage(e.to_string()))
    }

    /// List committed raw events in stable seq order.
    pub fn list_session_events(
        &self,
        session_id: EntityId,
        filter: &SessionEventFilter,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        let (types, roles, limit) = filter_json(filter)?;
        let sql = format!(
            "SELECT {ALIASED_COLUMNS} FROM session_events e
             WHERE e.session_id = ?1 AND e.seq BETWEEN ?2 AND ?3
               AND (json_array_length(?4) = 0 OR e.event_type IN
                    (SELECT value FROM json_each(?4)))
               AND (json_array_length(?5) = 0 OR e.role IN
                    (SELECT value FROM json_each(?5)))
             ORDER BY e.seq LIMIT ?6"
        );
        self.query_events(
            &sql,
            params![
                session_id.to_string(),
                filter.from_seq,
                filter.to_seq,
                types,
                roles,
                limit
            ],
        )
    }

    /// List the history that a branch sees: its own events and those of the
    /// branches it was forked from, up to each fork.
    pub fn list_branch_history(
        &self,
        branch: EntityId,
        filter: &SessionEventFilter,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        self.over_branch_history(branch, filter, false, |scope, filter| {
            self.list_session_events(scope, filter)
        })
    }

    /// Search the same history as `list_branch_history`.
    pub fn search_branch_history(
        &self,
        branch: EntityId,
        query: &str,
        filter: &SessionEventFilter,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        self.over_branch_history(branch, filter, false, |scope, filter| {
            self.search_session_events(scope, query, filter)
        })
    }

    /// 从当前分支往祖先翻页，每段在 LIMIT 前按序号倒排。
    pub fn recent_branch_matches(
        &self,
        branch: EntityId,
        query: &str,
        filter: &SessionEventFilter,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        self.over_branch_history(branch, filter, true, |scope, filter| {
            self.ordered_matches(scope, query, filter, true)
        })
    }

    /// Read committed branch events of `event_types` in reverse seq order
    /// (`seq <= through`) in bounded chunks, releasing the ledger lock between
    /// chunks so callers can filter without holding the mutex.
    ///
    /// Returns `(rows_scanned, last_examined_seq, scan_capped)`.
    pub fn scan_branch_history_reverse<F>(
        &self,
        branch: EntityId,
        through: i64,
        event_types: &[&str],
        chunk_size: usize,
        max_scan: usize,
        mut visit: F,
    ) -> Result<(usize, Option<i64>, bool), ShenkoError>
    where
        F: FnMut(StoredSessionEvent) -> Result<bool, ShenkoError>,
    {
        if through < 0 || chunk_size == 0 || max_scan == 0 || event_types.is_empty() {
            return Ok((0, None, false));
        }
        let types_json = serde_json::to_string(event_types)
            .map_err(|e| ShenkoError::other(e.to_string()))?;
        let segments = {
            let conn = self.ledger.conn.lock();
            crate::subject_branches::history_segments(&conn, branch, 0, through)?
        };
        let sql = format!(
            "SELECT {ALIASED_COLUMNS} FROM session_events e
             WHERE e.session_id = ?1 AND e.seq BETWEEN ?2 AND ?3
               AND e.event_type IN (SELECT value FROM json_each(?4))
             ORDER BY e.seq DESC LIMIT ?5"
        );
        let mut scanned = 0usize;
        let mut last_examined = None;
        let mut capped = false;
        let rev_segments: Vec<_> = segments.into_iter().rev().collect();
        'segments: for (seg_idx, (scope, seg_lo, mut seg_hi)) in rev_segments.iter().copied().enumerate() {
            let has_older_segments = seg_idx + 1 < rev_segments.len();
            while seg_hi >= seg_lo {
                if scanned >= max_scan {
                    capped = true;
                    break 'segments;
                }
                let take = chunk_size.min(max_scan - scanned);
                let chunk = self.query_events(
                    &sql,
                    params![
                        scope.to_string(),
                        seg_lo,
                        seg_hi,
                        types_json.as_str(),
                        i64::try_from(take)
                            .map_err(|_| ShenkoError::other("chunk exceeds SQLite INTEGER"))?
                    ],
                )?;
                if chunk.is_empty() {
                    break;
                }
                let full_chunk = chunk.len() == take;
                for event in chunk {
                    scanned += 1;
                    last_examined = Some(event.seq);
                    seg_hi = event.seq - 1;
                    let keep_going = visit(event)?;
                    if !keep_going {
                        return Ok((scanned, last_examined, false));
                    }
                    if scanned >= max_scan {
                        if (full_chunk && seg_hi >= seg_lo) || has_older_segments {
                            capped = true;
                        }
                        break 'segments;
                    }
                }
                if !full_chunk {
                    break;
                }
            }
        }
        Ok((scanned, last_examined, capped))
    }

    fn over_branch_history(
        &self,
        branch: EntityId,
        filter: &SessionEventFilter,
        newest: bool,
        read: impl Fn(EntityId, &SessionEventFilter) -> Result<Vec<StoredSessionEvent>, ShenkoError>,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        let mut segments = crate::subject_branches::history_segments(
            &self.ledger.conn.lock(),
            branch,
            filter.from_seq,
            filter.to_seq,
        )?;
        if newest {
            segments.reverse();
        }
        let mut events = Vec::new();
        for (scope, from_seq, to_seq) in segments {
            let limit = filter.limit.saturating_sub(events.len());
            if limit == 0 { break; }
            events.extend(read(scope, &SessionEventFilter { from_seq, to_seq, limit, ..filter.clone() })?);
        }
        Ok(events)
    }

    /// Search the raw payload without making the derived index a truth source.
    /// CJK and mixed queries use literal substring matching because unicode61
    /// does not segment Han text. Multi-word queries use tokenized case-insensitive
    /// AND intersection with a ranked OR fallback (preserving quoted exact phrases).
    /// Single non-CJK terms use FTS5, with raw substring fallback if damaged.
    pub fn search_session_events(
        &self,
        session_id: EntityId,
        query: &str,
        filter: &SessionEventFilter,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        self.ordered_matches(session_id, query, filter, false)
    }

    fn ordered_matches(
        &self,
        session_id: EntityId,
        query: &str,
        filter: &SessionEventFilter,
        newest: bool,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        let order = if newest {
            "e.seq DESC"
        } else {
            "matches.score DESC, e.seq"
        };
        let query = query.trim();
        if query.is_empty() {
            return Ok(vec![]);
        }
        let terms = crate::memory::search_terms(query);
        if terms.is_empty() {
            return Ok(vec![]);
        }
        if terms.len() == 1 {
            let term = terms[0];
            if crate::memory::contains_cjk(term) || query.contains('"') {
                return self.search_session_events_like(session_id, term, filter, newest);
            }
            return match self.search_session_events_fts(session_id, term, filter, newest) {
                Ok(events) => Ok(events),
                Err(error) => {
                    tracing::debug!(%error, "raw history FTS failed; using raw substring fallback");
                    self.search_session_events_like(session_id, term, filter, newest)
                }
            };
        }
        let (types, roles, limit) = filter_json(filter)?;
        let ranked = crate::memory::ranked_matches("session_events e", "e.rowid", "e.data",
            "e.session_id = ?1 AND e.seq BETWEEN ?2 AND ?3
             AND (json_array_length(?4) = 0 OR e.event_type IN (SELECT value FROM json_each(?4)))
             AND (json_array_length(?5) = 0 OR e.role IN (SELECT value FROM json_each(?5)))");
        let sql = format!("{ranked} SELECT {ALIASED_COLUMNS} FROM matches
            JOIN session_events e ON e.rowid = matches.id
            ORDER BY {order} LIMIT ?"
        );
        self.query_events(
            &sql,
            params![
                session_id.to_string(),
                filter.from_seq,
                filter.to_seq,
                types,
                roles,
                crate::memory::search_patterns(&terms)?,
                limit
            ],
        )
    }

    fn search_session_events_fts(
        &self,
        session_id: EntityId,
        query: &str,
        filter: &SessionEventFilter,
        newest: bool,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        let direction = if newest { "DESC" } else { "ASC" };
        let (types, roles, limit) = filter_json(filter)?;
        let quoted = format!("\"{}\"", query.replace('"', "\"\""));
        let sql = format!(
            "SELECT {ALIASED_COLUMNS}
               FROM session_events_fts f
               JOIN session_events e ON e.rowid = f.rowid
             WHERE session_events_fts MATCH ?1
               AND e.session_id = ?2 AND e.seq BETWEEN ?3 AND ?4
               AND (json_array_length(?5) = 0 OR e.event_type IN
                    (SELECT value FROM json_each(?5)))
               AND (json_array_length(?6) = 0 OR e.role IN
                    (SELECT value FROM json_each(?6)))
             ORDER BY e.seq {direction} LIMIT ?7"
        );
        self.query_events(
            &sql,
            params![
                quoted,
                session_id.to_string(),
                filter.from_seq,
                filter.to_seq,
                types,
                roles,
                limit
            ],
        )
    }

    fn search_session_events_like(
        &self,
        session_id: EntityId,
        query: &str,
        filter: &SessionEventFilter,
        newest: bool,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        let direction = if newest { "DESC" } else { "ASC" };
        let (types, roles, limit) = filter_json(filter)?;
        let sql = format!(
            "SELECT {ALIASED_COLUMNS} FROM session_events e
             WHERE e.session_id = ?1 AND e.seq BETWEEN ?2 AND ?3
               AND e.data LIKE ?4 ESCAPE '\\'
               AND (json_array_length(?5) = 0 OR e.event_type IN
                    (SELECT value FROM json_each(?5)))
               AND (json_array_length(?6) = 0 OR e.role IN
                    (SELECT value FROM json_each(?6)))
             ORDER BY e.seq {direction} LIMIT ?7"
        );
        self.query_events(
            &sql,
            params![
                session_id.to_string(),
                filter.from_seq,
                filter.to_seq,
                crate::memory::like_pattern(query),
                types,
                roles,
                limit
            ],
        )
    }

    fn query_events(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare_cached(sql)
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        let rows = stmt
            .query_map(params, row)
            .map_err(|e| ShenkoError::storage(e.to_string()))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        drop(stmt);
        drop(conn);
        rows.into_iter().map(parse_row).collect()
    }
}

fn filter_json(filter: &SessionEventFilter) -> Result<(String, String, i64), ShenkoError> {
    Ok((
        serde_json::to_string(&filter.event_types)
            .map_err(|e| ShenkoError::other(e.to_string()))?,
        serde_json::to_string(&filter.roles).map_err(|e| ShenkoError::other(e.to_string()))?,
        i64::try_from(filter.limit)
            .map_err(|_| ShenkoError::other("history limit exceeds SQLite INTEGER"))?,
    ))
}

#[cfg(test)]
mod tests;
