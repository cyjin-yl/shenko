//! What the reader of the history found out about an assistant row: whether
//! the recorded model outcome holds only chat reasoning. The answer comes from
//! the step and the raw provider response of that row, and none of them
//! changes, so it is read once. An answer names the fact that it was found
//! for, and serves no other. The rows are local and can be rebuilt.

use std::{collections::HashMap, sync::Arc};

use rusqlite::params;
use shenko_types::{error::ShenkoError, ids::{BranchId, EntityId}, object::{Digest, ObjectRef}};

use crate::{session_events::StoredSessionEvent, store::{Store, storage_error}};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS local_known_reasoning (
    session_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    fact TEXT NOT NULL,
    rules INTEGER NOT NULL,
    found INTEGER NOT NULL,
    reasoning TEXT,
    PRIMARY KEY (session_id, seq)
) WITHOUT ROWID;
";

/// Raise this when the same outcome gives another answer.
const RULES: u32 = 1;
/// Bounds on the answers held in memory, and on those that wait to be written:
/// rows and retained reasoning text. They are dropped when either is exceeded.
const MEMO_ROWS: usize = 16_384;
const MEMO_TEXT_BYTES: usize = 8 << 20;
/// Answers written together.
const WRITE_ROWS: usize = 256;

/// The recorded fact of an assistant row. Its digest covers the step, the
/// request, the result and the outcome that the answer was verified against.
#[derive(serde::Serialize, serde::Deserialize)]
struct ModelFact {
    step_id: EntityId, request_id: EntityId, model_result_ref: ObjectRef, model_outcome_ref: ObjectRef,
}

#[derive(Clone)]
enum Answer {
    Absent,
    /// The reasoning equals the text of the row.
    SameText,
    /// The text of the row was blank; this is the reasoning.
    Other(Arc<str>),
}

impl Answer {
    fn reasoning(&self, text: &str) -> Option<String> {
        match self {
            Self::Absent => None,
            Self::SameText => Some(text.to_owned()),
            Self::Other(reasoning) => Some(reasoning.to_string()),
        }
    }
}

type Key = (EntityId, i64);
type Found = (Digest, Answer);

/// Answers for a part of the history, read together.
#[derive(Default)]
pub struct KnownReasoning(HashMap<Key, Found>);

#[derive(Default)]
pub(crate) struct ReasoningMemo {
    answers: HashMap<Key, Found>,
    text_bytes: usize,
    unsaved: Vec<(Key, Found)>,
    unsaved_bytes: usize,
}

impl ReasoningMemo {
    /// Returns the answers to write when enough of them are waiting.
    fn insert(&mut self, key: Key, found: Found) -> Vec<(Key, Found)> {
        let bytes = match &found.1 { Answer::Other(reasoning) => reasoning.len(), _ => 0 };
        if bytes > MEMO_TEXT_BYTES / 4 { return Vec::new(); }
        if self.answers.len() >= MEMO_ROWS || self.text_bytes + bytes > MEMO_TEXT_BYTES {
            self.answers.clear();
            self.text_bytes = 0;
        }
        if self.answers.insert(key, found.clone()).is_none() { self.text_bytes += bytes; }
        self.unsaved.push((key, found));
        self.unsaved_bytes += bytes;
        if self.unsaved.len() < WRITE_ROWS && self.unsaved_bytes < MEMO_TEXT_BYTES / 2 { return Vec::new(); }
        self.unsaved_bytes = 0;
        std::mem::take(&mut self.unsaved)
    }

    /// The store was busy: write these with the next ones, if there is room.
    fn put_back(&mut self, answers: Vec<(Key, Found)>) {
        let bytes: usize = answers.iter().map(|(_, (_, answer))| match answer {
            Answer::Other(reasoning) => reasoning.len(), _ => 0,
        }).sum();
        if self.unsaved.len() + answers.len() > MEMO_ROWS || self.unsaved_bytes + bytes > MEMO_TEXT_BYTES { return; }
        self.unsaved.extend(answers);
        self.unsaved_bytes += bytes;
    }
}

impl Store {
    /// `ranges` are inclusive.
    pub fn known_reasoning(&self, ranges: &[(EntityId, i64, i64)]) -> Result<KnownReasoning, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut query = conn.prepare_cached(
            "SELECT seq, found, reasoning, fact FROM local_known_reasoning
             WHERE session_id=?1 AND seq BETWEEN ?2 AND ?3 AND rules=?4").map_err(storage_error)?;
        let mut known = HashMap::new();
        for (session_id, from, to) in ranges {
            let rows = query.query_map(params![session_id.to_string(), from, to, RULES], |row| {
                let reasoning: Option<String> = row.get(2)?;
                let answer = match (row.get(1)?, reasoning) {
                    (false, _) => Answer::Absent,
                    (true, None) => Answer::SameText,
                    (true, Some(reasoning)) => Answer::Other(reasoning.into()),
                };
                Ok((row.get(0)?, (Digest(row.get(3)?), answer)))
            }).map_err(storage_error)?;
            for row in rows {
                let (seq, answer) = row.map_err(storage_error)?;
                known.insert((*session_id, seq), answer);
            }
        }
        Ok(KnownReasoning(known))
    }

    /// Verify an assistant row of the history against its recorded model
    /// outcome before exposing reasoning. The provider response need not remain
    /// in memory; the outcome object is read once per row.
    pub fn historical_reasoning_only(
        &self, event: &StoredSessionEvent, text: &str, known: &KnownReasoning,
    ) -> Result<Option<String>, ShenkoError> {
        if event.event_type != "assistant" { return Ok(None); }
        let Ok(fact) = serde_json::from_str::<ModelFact>(&event.data) else { return Ok(None); };
        if fact.model_result_ref.digest != Digest::blake3(text.as_bytes()) { return Ok(None); }
        let identity = Digest::blake3(&serde_json::to_vec(&fact)?);
        let key = (event.session_id, event.seq);
        let memo = self.reasoning_memo.lock().answers.get(&key).cloned();
        if let Some((_, answer)) = known.0.get(&key).or(memo.as_ref()).filter(|(verified, _)| *verified == identity) {
            return Ok(answer.reasoning(text));
        }
        let Some(step) = self.get_step(&BranchId(event.session_id.0), fact.step_id)? else { return Ok(None); };
        if step.active_request_id != Some(fact.request_id)
            || step.model_outcome_ref.as_ref() != Some(&fact.model_outcome_ref)
            || step.model_result_ref.as_ref() != Some(&fact.model_result_ref)
        { return Ok(None); }
        let answer = match self.recorded_model_outcome(&step)?.chat_reasoning_for_result(text) {
            None => Answer::Absent,
            Some(reasoning) if reasoning == text => Answer::SameText,
            Some(reasoning) => Answer::Other(reasoning.into()),
        };
        let reasoning = answer.reasoning(text);
        let unsaved = self.reasoning_memo.lock().insert(key, (identity, answer));
        if !unsaved.is_empty() && !self.remember_reasoning(&unsaved) { self.reasoning_memo.lock().put_back(unsaved); }
        Ok(reasoning)
    }

    fn remember_reasoning(&self, answers: &[(Key, Found)]) -> bool {
        self.remember("reasoning of past answers", |tx| {
            let mut insert = tx.prepare_cached(
                "INSERT OR REPLACE INTO local_known_reasoning VALUES (?1,?2,?3,?4,?5,?6)")?;
            for ((session_id, seq), (fact, answer)) in answers {
                let (found, reasoning) = match answer {
                    Answer::Absent => (false, None),
                    Answer::SameText => (true, None),
                    Answer::Other(reasoning) => (true, Some(&**reasoning)),
                };
                insert.execute(params![session_id.to_string(), seq, fact.0, RULES, found, reasoning])?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_kept_together_and_read_by_range() {
        let root = std::env::temp_dir().join(format!("shenko-known-reasoning-{}", EntityId::new()));
        let store = Arc::new(Store::open(root.join("shenko.db"), root.join("cas")).unwrap());
        let view = store.cancellable_history_view(|| false).unwrap();
        let session_id = EntityId::new();
        let fact = Digest::blake3(b"fact");
        let mut written = 0;
        for seq in 0..WRITE_ROWS as i64 {
            let answer = match seq { 0 => Answer::Absent, 1 => Answer::SameText, _ => Answer::Other("thought".into()) };
            // Half of the answers come from a read view of the same store.
            let unsaved = [&store, &view][seq as usize % 2].reasoning_memo.lock().insert((session_id, seq), (fact.clone(), answer));
            written += unsaved.len();
            if !unsaved.is_empty() { assert!(view.remember_reasoning(&unsaved)); }
        }
        assert_eq!(written, WRITE_ROWS);
        let known = store.known_reasoning(&[(session_id, 0, 2)]).unwrap();
        assert_eq!(known.0.len(), 3, "only the range");
        let read = |seq| known.0[&(session_id, seq)].1.reasoning("text");
        assert_eq!((read(0), read(1), read(2)), (None, Some("text".into()), Some("thought".into())));
        // Text that waits to be written counts, also while the store is busy.
        let mut memo = ReasoningMemo::default();
        for seq in 0..1000 {
            let batch = memo.insert((session_id, seq), (fact.clone(), Answer::Other("t".repeat(1 << 20).into())));
            memo.put_back(batch);
            assert!(memo.unsaved_bytes <= MEMO_TEXT_BYTES && memo.unsaved.len() <= 8);
        }
        assert!(memo.insert((session_id, 1), (fact, Answer::Other("t".repeat(MEMO_TEXT_BYTES).into()))).is_empty());
        drop((view, store));
        let _ = std::fs::remove_dir_all(root);
    }
}
