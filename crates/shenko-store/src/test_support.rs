//! Observe the SQLite writer owned by a test installation.

use rusqlite::hooks::{AuthContext, Authorization};

use crate::Store;

pub fn set_sqlite_authorizer<F>(store: &Store, authorizer: Option<F>)
where
    F: for<'r> FnMut(AuthContext<'r>) -> Authorization + Send + 'static,
{
    store.ledger.conn.lock().authorizer(authorizer);
}

/// Work actually performed by one SQLite statement on the Store writer.
/// Rows count SQLite TRACE_ROW deliveries, including the row on which a
/// borrowed-value capture refuses; they do not count retained owned cells.
#[derive(Debug, serde::Serialize)]
pub struct SqliteStatementWork {
    pub sql: String,
    pub rows: u64,
    pub fullscan_steps: i32,
    pub vm_steps: i32,
    pub profile_nanoseconds: u64,
}

struct SqliteWork<F> {
    rows: std::collections::BTreeMap<usize, u64>,
    statements: Vec<SqliteStatementWork>,
    completed: F,
    callback_panic: Option<Box<dyn std::any::Any + Send>>,
}

struct SqliteWorkObserver<'a, F> {
    store: &'a Store,
    state: Box<SqliteWork<F>>,
}

unsafe extern "C" fn observe_sqlite_work<F: FnMut(&SqliteStatementWork) + Send>(
    event: std::ffi::c_uint,
    context: *mut std::ffi::c_void,
    statement: *mut std::ffi::c_void,
    detail: *mut std::ffi::c_void,
) -> std::ffi::c_int {
    use rusqlite::ffi;
    // SQLite invokes this synchronously under the Store connection lock.
    // The observer owns the stable Box until it detaches this callback.
    let state = unsafe { &mut *context.cast::<SqliteWork<F>>() };
    if event == ffi::SQLITE_TRACE_ROW as u32 {
        *state.rows.entry(statement as usize).or_default() += 1;
    } else if event == ffi::SQLITE_TRACE_PROFILE as u32 {
        let stmt = statement.cast::<ffi::sqlite3_stmt>();
        // PROFILE supplies a live statement and a pointer to elapsed ns.
        // Reset statement counters so cached executions remain independent.
        let (sql, fullscan_steps, vm_steps, profile_nanoseconds) = unsafe {
            let sql = ffi::sqlite3_sql(stmt);
            (
                if sql.is_null() { String::new() } else {
                    std::ffi::CStr::from_ptr(sql).to_string_lossy().into_owned()
                },
                ffi::sqlite3_stmt_status(stmt, ffi::SQLITE_STMTSTATUS_FULLSCAN_STEP, 1),
                ffi::sqlite3_stmt_status(stmt, ffi::SQLITE_STMTSTATUS_VM_STEP, 1),
                *detail.cast::<u64>(),
            )
        };
        let work = SqliteStatementWork {
            sql, rows: state.rows.remove(&(statement as usize)).unwrap_or(0),
            fullscan_steps, vm_steps, profile_nanoseconds,
        };
        // A test callback must never unwind across SQLite's C boundary.
        // Detach the observer before resuming its original panic below.
        if state.callback_panic.is_none() {
            state.callback_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (state.completed)(&work);
            })).err();
        }
        state.statements.push(work);
    }
    0
}

impl<F> Drop for SqliteWorkObserver<'_, F> {
    fn drop(&mut self) {
        let conn = self.store.ledger.conn.lock();
        // Detach before freeing the callback context, also during unwinding.
        unsafe { rusqlite::ffi::sqlite3_trace_v2(conn.handle(), 0, None, std::ptr::null_mut()); }
    }
}

/// Observe a normal public Store consumer without changing its authorizer,
/// preupdate callback, budgets or connection ownership. This module exists
/// only with test-support; SQLite already supplies these counters and hooks.
/// Use on an otherwise idle fixture with no existing trace observer.
pub fn with_sqlite_work_observation<T>(store: &Store, run: impl FnOnce() -> T)
    -> (T, Vec<SqliteStatementWork>)
{
    with_sqlite_statement_completion(store, |_| {}, run)
}

/// Observe completed real statements while a public Store consumer runs.
/// Completion runs synchronously under the connection lock: it may coordinate
/// another connection, but must not re-enter this Store. Unlike an authorizer,
/// a completed zero-row lookup establishes that the requested row was absent.
/// Use only on an otherwise idle fixture with no existing trace observer.
pub fn with_sqlite_statement_completion<T, F>(store: &Store, completed: F, run: impl FnOnce() -> T)
    -> (T, Vec<SqliteStatementWork>)
where
    F: FnMut(&SqliteStatementWork) + Send,
{
    use rusqlite::ffi;
    let mut observer = SqliteWorkObserver { store, state: Box::new(SqliteWork {
        rows: std::collections::BTreeMap::new(), statements: Vec::new(), completed,
        callback_panic: None,
    }) };
    {
        let conn = store.ledger.conn.lock();
        // Cached statements may predate this window. Discard their old work
        // before installing the observer, without executing any SQL.
        unsafe {
            let db = conn.handle();
            let mut stmt = ffi::sqlite3_next_stmt(db, std::ptr::null_mut());
            while !stmt.is_null() {
                ffi::sqlite3_stmt_status(stmt, ffi::SQLITE_STMTSTATUS_FULLSCAN_STEP, 1);
                ffi::sqlite3_stmt_status(stmt, ffi::SQLITE_STMTSTATUS_VM_STEP, 1);
                stmt = ffi::sqlite3_next_stmt(db, stmt);
            }
            let status = ffi::sqlite3_trace_v2(db,
                (ffi::SQLITE_TRACE_ROW | ffi::SQLITE_TRACE_PROFILE) as u32,
                Some(observe_sqlite_work::<F>),
                (&mut *observer.state as *mut SqliteWork<F>).cast());
            assert_eq!(status, ffi::SQLITE_OK, "install SQLite work observer");
        }
    }
    let result = run();
    let statements = std::mem::take(&mut observer.state.statements);
    let callback_panic = observer.state.callback_panic.take();
    drop(observer);
    if let Some(panic) = callback_panic {
        std::panic::resume_unwind(panic);
    }
    (result, statements)
}

/// Deterministic observation/delay hook for scoped read-range computation.
/// Only compiled with `test-support`; production builds carry no hook.
pub type ScopedReadHook = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

// S1 capture is synchronous. Install on the commit thread so a parallel
// fixture cannot trigger or replace this observation.
thread_local! {
    static SCOPED_READ_HOOK: std::cell::RefCell<Option<ScopedReadHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Replace this thread's scoped read hook, returning the previous one.
pub fn set_scoped_read_hook(hook: Option<ScopedReadHook>) -> Option<ScopedReadHook> {
    SCOPED_READ_HOOK.with(|slot| slot.replace(hook))
}

pub(crate) fn scoped_read_hook(table: &str) {
    let hook = SCOPED_READ_HOOK.with_borrow(Clone::clone);
    if let Some(hook) = hook { hook(table); }
}

/// Deterministic blocking hook at the start of a CAS seal. Only compiled with
/// `test-support`; production builds carry no hook. S1 commits seal
/// synchronously on the commit thread, so install it on that thread to hold
/// the seal open while another thread observes the installation permit.
pub type CasSealHook = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

thread_local! {
    static CAS_SEAL_HOOK: std::cell::RefCell<Option<CasSealHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Replace this thread's CAS seal hook, returning the previous one.
pub fn set_cas_seal_hook(hook: Option<CasSealHook>) -> Option<CasSealHook> {
    CAS_SEAL_HOOK.with(|slot| slot.replace(hook))
}

pub(crate) fn cas_seal_hook(codec_name: &str) {
    let hook = CAS_SEAL_HOOK.with_borrow(Clone::clone);
    if let Some(hook) = hook { hook(codec_name); }
}
