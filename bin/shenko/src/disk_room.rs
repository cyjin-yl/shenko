//! Room on the disk that holds the subject's data.
//!
//! A write that finds no room ends the process, and a service manager gives up
//! on a process that keeps ending. So a step begins only while there is room
//! to finish it, and a start waits for room instead of failing.
use std::{path::Path, time::Duration};

use shenko_types::error::ShenkoError;

/// What a running step, its receipts and arriving messages may still need.
const FLOOR_BYTES: u64 = 256 << 20;
/// More than the floor, so that work does not stop again at once.
const RESUME_BYTES: u64 = 320 << 20;
const POLL: Duration = Duration::from_secs(1);

/// Free bytes for this user, or nothing when the system does not say. An
/// unreadable answer is no reason to stop.
fn free_bytes(folder: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let folder = std::ffi::CString::new(folder.as_os_str().as_bytes()).ok()?;
    let mut answer = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // Safety: `folder` ends with NUL and `answer` is only read after success.
    let answer = unsafe {
        if libc::statvfs(folder.as_ptr(), answer.as_mut_ptr()) != 0 {
            return None;
        }
        answer.assume_init()
    };
    Some((answer.f_bavail as u64).saturating_mul(answer.f_frsize as u64))
}

pub(crate) fn enough(folder: &Path) -> bool {
    free_bytes(folder).is_none_or(|free| free >= FLOOR_BYTES)
}

fn still_short(folder: &Path) -> bool {
    free_bytes(folder).is_some_and(|free| free < RESUME_BYTES)
}

/// A start opens the databases, and even that needs to write. Nothing is held
/// yet and no signal handler is installed, so an ordinary stop still works.
pub(crate) fn wait_before_start(folder: &Path) {
    if enough(folder) { return; }
    tracing::warn!(folder=%folder.display(), free_bytes = free_bytes(folder),
        "too little room on the disk to start; waiting for more");
    while still_short(folder) {
        std::thread::sleep(POLL);
    }
}

/// Returns at once while there is room. Otherwise says so once, then waits
/// until something else has freed enough; `check` may end the wait.
pub(crate) async fn wait(folder: &Path, say: impl Fn(Option<shenko_ui::ws::SubjectBlockedState>),
    check: impl Fn() -> Result<bool, ShenkoError>) -> Result<(), ShenkoError> {
    if enough(folder) { return Ok(()); }
    let free = free_bytes(folder).unwrap_or_default() >> 20;
    let required = RESUME_BYTES >> 20;
    tracing::warn!(folder=%folder.display(), free_mib = free, "too little room on the disk; waiting for more");
    let mut blocked = shenko_ui::ws::SubjectBlockedState::new(
        "disk_low",
        "error",
        format!("数据盘只剩 {free} MB，暂时写不下新内容；腾出至少 {required} MB 后会自动继续。"),
    );
    blocked.free_mib = Some(free);
    blocked.required_mib = Some(required);
    say(Some(blocked));
    while still_short(folder) {
        if check()? { return Ok(()); }
        tokio::time::sleep(POLL).await;
    }
    tracing::info!(folder=%folder.display(), "there is room on the disk again");
    say(None);
    Ok(())
}
