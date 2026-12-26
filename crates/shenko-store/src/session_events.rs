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
        let mut stmt = conn.prepare_cached(
            "SELECT session_id, agent_id, started_at, data FROM raw_sessions
             WHERE agent_id = ?1 AND (?2 IS NULL OR session_id > ?2)
             ORDER BY session_id LIMIT ?3",
        ).map_err(|e| ShenkoError::storage(e.to_string()))?;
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
    pub fn list_branch_history(&self, branch: EntityId, filter: &SessionEventFilter) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        self.over_branch_history(branch, filter, |scope, filter| self.list_session_events(scope, filter))
    }

    /// Search the same history as `list_branch_history`.
    pub fn search_branch_history(&self, branch: EntityId, query: &str, filter: &SessionEventFilter) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        self.over_branch_history(branch, filter, |scope, filter| self.search_session_events(scope, query, filter))
    }

    fn over_branch_history(
        &self, branch: EntityId, filter: &SessionEventFilter,
        read: impl Fn(EntityId, &SessionEventFilter) -> Result<Vec<StoredSessionEvent>, ShenkoError>,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        let segments = crate::subject_branches::history_segments(&self.ledger.conn.lock(), branch, filter.from_seq, filter.to_seq)?;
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
        let query = query.trim();
        if query.is_empty() {
            return Ok(vec![]);
        }
        let terms = crate::memory::parse_memory_search_terms(query);
        if terms.is_empty() {
            return Ok(vec![]);
        }
        if terms.len() == 1 {
            let term = &terms[0];
            if crate::memory::contains_cjk(term) {
                return self.search_session_events_like(session_id, term, filter);
            }
            return match self.search_session_events_fts(session_id, term, filter) {
                Ok(events) => Ok(events),
                Err(error) => {
                    tracing::debug!(%error, "raw history FTS failed; using raw substring fallback");
                    self.search_session_events_like(session_id, term, filter)
                }
            };
        }
        let exact_and = self.search_session_events_multi_term(session_id, &terms, filter, false)?;
        if !exact_and.is_empty() {
            return Ok(exact_and);
        }
        self.search_session_events_multi_term(session_id, &terms, filter, true)
    }

    fn search_session_events_multi_term(
        &self,
        session_id: EntityId,
        terms: &[String],
        filter: &SessionEventFilter,
        ranked_or_fallback: bool,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        let (types, roles, limit) = filter_json(filter)?;
        let patterns: Vec<String> = terms.iter().map(|t| crate::memory::like_pattern(t)).collect();
        let mut values: Vec<rusqlite::types::Value> = vec![
            session_id.to_string().into(),
            filter.from_seq.into(),
            filter.to_seq.into(),
            types.into(),
            roles.into(),
        ];
        let (term_clause, order) = if ranked_or_fallback {
            let or_clause = vec!["e.data LIKE ? ESCAPE '\\'"; patterns.len()].join(" OR ");
            values.extend(patterns.iter().cloned().map(rusqlite::types::Value::from));
            let score_expr = vec![
                "CASE WHEN e.data LIKE ? ESCAPE '\\' THEN 1 ELSE 0 END";
                patterns.len()
            ]
            .join(" + ");
            values.extend(patterns.into_iter().map(rusqlite::types::Value::from));
            (format!("({or_clause})"), format!("({score_expr}) DESC, e.seq ASC"))
        } else {
            let and_clause = vec!["e.data LIKE ? ESCAPE '\\'"; patterns.len()].join(" AND ");
            values.extend(patterns.into_iter().map(rusqlite::types::Value::from));
            (and_clause, "e.seq ASC".to_string())
        };
        values.push(limit.into());
        let sql = format!(
            "SELECT {ALIASED_COLUMNS} FROM session_events e
             WHERE e.session_id = ? AND e.seq BETWEEN ? AND ?
               AND (json_array_length(?) = 0 OR e.event_type IN
                    (SELECT value FROM json_each(?)))
               AND (json_array_length(?) = 0 OR e.role IN
                    (SELECT value FROM json_each(?)))
               AND {term_clause}
             ORDER BY {order} LIMIT ?"
        );
        // Duplicate the json filter params because each guard uses its parameter twice.
        let mut bound = Vec::with_capacity(values.len() + 2);
        bound.push(values[0].clone());
        bound.push(values[1].clone());
        bound.push(values[2].clone());
        bound.push(values[3].clone());
        bound.push(values[3].clone());
        bound.push(values[4].clone());
        bound.push(values[4].clone());
        bound.extend(values.into_iter().skip(5));
        self.query_events(&sql, rusqlite::params_from_iter(bound))
    }

    fn search_session_events_fts(
        &self,
        session_id: EntityId,
        query: &str,
        filter: &SessionEventFilter,
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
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
             ORDER BY e.seq LIMIT ?7"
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
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        let (types, roles, limit) = filter_json(filter)?;
        let sql = format!(
            "SELECT {ALIASED_COLUMNS} FROM session_events e
             WHERE e.session_id = ?1 AND e.seq BETWEEN ?2 AND ?3
               AND e.data LIKE ?4 ESCAPE '\\'
               AND (json_array_length(?5) = 0 OR e.event_type IN
                    (SELECT value FROM json_each(?5)))
               AND (json_array_length(?6) = 0 OR e.role IN
                    (SELECT value FROM json_each(?6)))
             ORDER BY e.seq LIMIT ?7"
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
