//! Opt-in, non-durable wall-time observations of synchronous Store work.
//!
//! These events are diagnostics, never authority or execution receipts. A
//! scope's end means that its stack frame exited, including early error and
//! unwind paths; it does not assert a successful commit or physical send.
//!
//! [`Span`] extends the same channel and gate to work that suspends across an
//! await, so the subject loop that drives the Store reports its own phases
//! through the identical bounded queue and log target.
use std::{
    cell::RefCell,
    marker::PhantomData,
    rc::Rc,
    sync::{OnceLock, atomic::{AtomicU64, Ordering}, mpsc::{self, SyncSender}},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;
use shenko_types::ids::EntityId;

#[derive(Clone, Copy, Default, Serialize)]
pub struct Binding {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject_id: Option<EntityId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<EntityId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<EntityId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<EntityId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_id: Option<EntityId>,
}

impl Binding {
    fn inherit(self, parent: Self) -> Self {
        Self {
            subject_id: self.subject_id.or(parent.subject_id),
            task_id: self.task_id.or(parent.task_id),
            operation_id: self.operation_id.or(parent.operation_id),
            attempt_id: self.attempt_id.or(parent.attempt_id),
            action_id: self.action_id.or(parent.action_id),
        }
    }
}

#[derive(Clone, Copy)]
struct Frame {
    id: u64,
    binding: Binding,
}

thread_local! {
    static STACK: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static SINK: OnceLock<Option<SyncSender<Message>>> = OnceLock::new();

enum Message {
    Emit(tracing::Dispatch, Box<dyn FnOnce() + Send>),
    #[cfg(test)]
    Flush(SyncSender<()>),
}

fn sink() -> Option<&'static SyncSender<Message>> {
    SINK.get_or_init(|| {
        // A slow diagnostic destination must never block an acquired Store
        // mutex or SQLite transaction. The bounded queue drops observations,
        // not product work; the next delivered event reports the loss count.
        let (sender, receiver) = mpsc::sync_channel::<Message>(512);
        std::thread::Builder::new().name("shenko-timing".into()).spawn(move || {
            while let Ok(message) = receiver.recv() {
                match message {
                    Message::Emit(dispatch, emit) => tracing::dispatcher::with_default(&dispatch, emit),
                    #[cfg(test)]
                    Message::Flush(ack) => { let _ = ack.try_send(()); }
                }
            }
        }).ok().map(|_| sender)
    }).as_ref()
}

/// Cannot cross an await, thread handoff or callback lifetime. Every measured
/// Store operation is synchronous, so nested phases have one unambiguous parent.
#[must_use]
pub struct Phase {
    observation: Option<Observation>,
    _synchronous: PhantomData<Rc<()>>,
}

struct Observation {
    frame: Frame,
    parent_id: Option<u64>,
    phase: &'static str,
    started: Instant,
    started_unix_us: u64,
}

#[derive(Clone, Serialize)]
struct Event {
    schema: u8,
    event: &'static str,
    pid: u32,
    scope_id: u64,
    parent_id: Option<u64>,
    phase: &'static str,
    started_unix_us: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_us: Option<u64>,
    dropped_before: u64,
    binding: Binding,
    /// The program's own statement text. Bound values never enter it.
    #[serde(skip_serializing_if = "Option::is_none")]
    statement: Option<String>,
}

impl Observation {
    /// A scope with no synchronous parent: it may suspend across an await, a
    /// thread handoff or a callback lifetime, so it never joins the
    /// thread-local nesting stack.
    fn root(phase: &'static str, binding: Binding) -> Self {
        Self {
            frame: Frame {
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                binding,
            },
            parent_id: None,
            phase,
            started: Instant::now(),
            started_unix_us: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|time| micros(time.as_micros()))
                .unwrap_or(0),
        }
    }

    fn emit(&self, event: &'static str, elapsed_us: Option<u64>) {
        // Only fixed phase labels, numeric time and typed identities enter the
        // event. Prompts, errors, endpoint URLs and credentials do not.
        let event = Event {
            schema: 1,
            event,
            pid: std::process::id(),
            scope_id: self.frame.id,
            parent_id: self.parent_id,
            phase: self.phase,
            started_unix_us: self.started_unix_us,
            elapsed_us,
            dropped_before: DROPPED.load(Ordering::Relaxed),
            binding: self.frame.binding,
            statement: None,
        };
        send(event);
    }
}

fn send(event: Event) {
    try_diagnostic(tracing::dispatcher::get_default(Clone::clone), move || {
        if let Ok(json) = serde_json::to_string(&event) {
            tracing::debug!(target: "shenko_timing", timing_json = %json, "store phase");
        }
    });
}

/// Submit only best-effort diagnostics. The shared bounded sink may drop
/// them under pressure. Never enqueue work that requires delivery.
pub fn try_diagnostic(dispatch: tracing::Dispatch, emit: impl FnOnce() + Send + 'static) {
    if sink().is_none_or(|sender| sender.try_send(Message::Emit(dispatch, Box::new(emit))).is_err()) {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Statements shorter than this are not worth a line.
const SLOW_STATEMENT: std::time::Duration = std::time::Duration::from_millis(10);

/// Report each slow statement of this connection under the phase that ran it.
pub(crate) fn observe_statements(conn: &mut rusqlite::Connection) {
    conn.profile(Some(|sql, elapsed| {
        if elapsed < SLOW_STATEMENT || !tracing::enabled!(target: "shenko_timing", tracing::Level::DEBUG) { return; }
        let parent = STACK.with(|stack| stack.borrow().last().copied());
        let elapsed_us = micros(elapsed.as_micros());
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|time| micros(time.as_micros())).unwrap_or(0);
        let end = Event {
            schema: 1,
            event: "end",
            pid: std::process::id(),
            scope_id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            parent_id: parent.map(|parent| parent.id),
            phase: "sqlite.slow_statement",
            started_unix_us: now.saturating_sub(elapsed_us),
            elapsed_us: Some(elapsed_us),
            dropped_before: DROPPED.load(Ordering::Relaxed),
            binding: parent.map(|parent| parent.binding).unwrap_or_default(),
            statement: Some(sql.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect()),
        };
        // Readers of this channel count only pairs, so a statement is one too.
        send(Event { event: "begin", elapsed_us: None, ..end.clone() });
        send(end);
    }));
}

impl Phase {
    pub fn new(phase: &'static str) -> Self {
        Self::bound(phase, Binding::default())
    }

    pub fn bound(phase: &'static str, binding: Binding) -> Self {
        // No clock, allocation, identity generation or thread-local work when
        // this target is disabled (the default info log level).
        let observation = tracing::enabled!(target: "shenko_timing", tracing::Level::DEBUG).then(|| {
            let (frame, parent_id) = STACK.with(|stack| {
                let mut stack = stack.borrow_mut();
                let parent = stack.last().copied();
                let frame = Frame {
                    id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                    binding: binding.inherit(parent.map(|parent| parent.binding).unwrap_or_default()),
                };
                stack.push(frame);
                (frame, parent.map(|parent| parent.id))
            });
            let observation = Observation {
                frame,
                parent_id,
                phase,
                started: Instant::now(),
                started_unix_us: SystemTime::now().duration_since(UNIX_EPOCH)
                    .map(|time| micros(time.as_micros())).unwrap_or(0),
            };
            observation.emit("begin", None);
            observation
        });
        Self { observation, _synchronous: PhantomData }
    }
}

impl Drop for Phase {
    fn drop(&mut self) {
        let Some(observation) = &self.observation else { return; };
        let elapsed_us = micros(observation.started.elapsed().as_micros());
        STACK.with(|stack| {
            // Diagnostics must not panic or change the observed operation if a
            // future caller accidentally drops a parent before its child.
            stack.borrow_mut().retain(|frame| frame.id != observation.frame.id);
        });
        observation.emit("end", Some(elapsed_us));
    }
}

fn micros(value: u128) -> u64 {
    value.min(u128::from(u64::MAX)) as u64
}

/// A wall-time scope whose frame may suspend: an `await` that parks the task,
/// a thread handoff or a callback that returns later. Unlike [`Phase`] it
/// reports no parent, so the measured interval is exactly this scope's own.
///
/// Scope `end` still means the guard left its stack frame, including early
/// error and unwind paths; it does not assert a successful outcome.
#[must_use]
pub struct Span {
    observation: Option<Observation>,
}

impl Span {
    pub fn new(phase: &'static str) -> Self {
        Self::bound(phase, Binding::default())
    }

    pub fn bound(phase: &'static str, binding: Binding) -> Self {
        // No clock, allocation, identity generation or thread-local work when
        // this target is disabled (the default info log level).
        let observation = tracing::enabled!(target: "shenko_timing", tracing::Level::DEBUG)
            .then(|| Observation::root(phase, binding));
        Self { observation }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        let Some(observation) = &self.observation else { return };
        let elapsed_us = micros(observation.started.elapsed().as_micros());
        observation.emit("end", Some(elapsed_us));
    }
}

pub fn measure<T>(phase: &'static str, work: impl FnOnce() -> T) -> T {
    let _phase = Phase::new(phase);
    work()
}

pub(crate) fn immediate(conn: &mut rusqlite::Connection) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    let _phase = Phase::new("sqlite.begin_immediate");
    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Mutex, time::Duration};
    use tracing::{Event, Metadata, Subscriber, span::{Attributes, Id, Record}};

    /// The queue is one per process. A test that fills it on purpose would
    /// make another one lose its lines.
    static QUEUE: Mutex<()> = Mutex::new(());

    #[test]
    fn slow_log_destination_drops_observations_without_blocking_sqlite() {
        use std::sync::atomic::AtomicBool;

        struct Blocked {
            first: AtomicBool,
            entered: SyncSender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl Subscriber for Blocked {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool { metadata.target() == "shenko_timing" }
            fn new_span(&self, _: &Attributes<'_>) -> Id { Id::from_u64(1) }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn event(&self, _: &Event<'_>) {
                if !self.first.swap(true, Ordering::Relaxed) {
                    self.entered.send(()).unwrap();
                    self.release.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
                }
            }
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
        }

        let _queue = QUEUE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (entered, observed) = mpsc::sync_channel(1);
        let (release, blocked) = mpsc::sync_channel(1);
        let subscriber = Blocked { first: AtomicBool::new(false), entered, release: Mutex::new(blocked) };
        tracing::subscriber::with_default(subscriber, || {
            drop(Phase::new("blocked_output"));
            observed.recv_timeout(Duration::from_secs(5)).unwrap();
            let before = DROPPED.load(Ordering::Relaxed);
            let mut conn = rusqlite::Connection::open_in_memory().unwrap();
            let tx = immediate(&mut conn).unwrap();
            tx.execute_batch("CREATE TABLE sample(value INTEGER); INSERT INTO sample VALUES(1)").unwrap();
            for _ in 0..600 { drop(Phase::new("while_transaction_open")); }
            tx.commit().unwrap();
            // Reaching this release while the subscriber is still blocked
            // proves that full-queue emission did not wait for that sink.
            assert!(DROPPED.load(Ordering::Relaxed) > before);
            release.send(()).unwrap();
            assert_eq!(conn.query_row("SELECT value FROM sample", [], |row| row.get::<_, i64>(0)).unwrap(), 1);
        });
        let (ack, delivered) = mpsc::sync_channel(1);
        sink().unwrap().send(Message::Flush(ack)).unwrap();
        delivered.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn a_slow_statement_is_reported_with_its_text_and_without_its_values() {
        #[derive(Clone, Default)]
        struct Lines(std::sync::Arc<Mutex<String>>);
        impl tracing::field::Visit for Lines {
            fn record_debug(&mut self, _: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.lock().unwrap().push_str(&format!("{value:?}\n"));
            }
        }
        impl Subscriber for Lines {
            fn enabled(&self, metadata: &Metadata<'_>) -> bool { metadata.target() == "shenko_timing" }
            fn new_span(&self, _: &Attributes<'_>) -> Id { Id::from_u64(1) }
            fn record(&self, _: &Id, _: &Record<'_>) {}
            fn record_follows_from(&self, _: &Id, _: &Id) {}
            fn event(&self, event: &Event<'_>) { event.record(&mut self.clone()); }
            fn enter(&self, _: &Id) {}
            fn exit(&self, _: &Id) {}
        }
        let _queue = QUEUE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let lines = Lines::default();
        tracing::subscriber::with_default(lines.clone(), || {
            let mut conn = rusqlite::Connection::open_in_memory().unwrap();
            observe_statements(&mut conn);
            // Another test's thread may have reached this log site first. It has
            // no subscriber, so tracing remembered the site as disabled.
            conn.query_row("WITH RECURSIVE first(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM first WHERE i<200000)
                SELECT count(*) FROM first", [], |_| Ok(())).unwrap();
            tracing::callsite::rebuild_interest_cache();
            conn.query_row("SELECT 1", [], |_| Ok(())).unwrap();
            conn.query_row("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2000000)
                SELECT count(*) FROM n WHERE i<>?1", ["private"], |_| Ok(())).unwrap();
        });
        let (ack, delivered) = mpsc::sync_channel(1);
        sink().unwrap().send(Message::Flush(ack)).unwrap();
        delivered.recv_timeout(Duration::from_secs(5)).unwrap();
        let lines = lines.0.lock().unwrap();
        assert_eq!(lines.matches("WITH RECURSIVE n(i)").count(), 2, "one begin and one end: {lines}");
        assert!(!lines.contains("SELECT 1\\\"") && !lines.contains("private"), "{lines}");
    }
}
