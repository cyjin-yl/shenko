//! Persistent subject inbox
use tokio::sync::{mpsc, Mutex};

// The event types are protocol data defined in `shenko-types`; the queue
// below carries them.
use shenko_types::inbox::InboxEvent;

/// Subject inbox — uses tokio::sync::Mutex so the guard is Send across .await.
pub struct Inbox {
    tx: mpsc::Sender<InboxEvent>,
    rx: Mutex<mpsc::Receiver<InboxEvent>>,
    closing: tokio_util::sync::CancellationToken,
}

impl Inbox {
    pub fn new(capacity: usize) -> Self {
        let (tx, rx) = mpsc::channel(capacity);
        Self { tx, rx: Mutex::new(rx), closing: tokio_util::sync::CancellationToken::new() }
    }

    /// Stop new in-memory admissions even while an owning Arc survives in main.
    pub async fn close(&self) {
        self.closing.cancel();
        self.rx.lock().await.close();
    }

    pub(crate) fn is_closing(&self) -> bool { self.closing.is_cancelled() }

    pub fn sender(&self) -> mpsc::Sender<InboxEvent> { self.tx.clone() }

    pub async fn recv_batch(&self, max: usize, timeout_ms: u64) -> Vec<InboxEvent> {
        let mut events = vec![];
        let mut rx = self.rx.lock().await;
        // First drain everything that is already buffered. A wake channel
        // that is full must be emptied completely: otherwise the dispatcher
        // blocks on a bounded buffer that only this consumer can empty, and
        // the subject's own next input is stuck behind it.
        while events.len() < max {
            match rx.try_recv() {
                Ok(event) => events.push(event),
                Err(_) => break,
            }
        }
        if events.len() >= max || events.iter().any(InboxEvent::is_interactive) {
            return events;
        }
        let deadline = tokio::time::Instant::now()
            + tokio::time::Duration::from_millis(timeout_ms);
        loop {
            let received = tokio::select! {
                biased;
                _ = self.closing.cancelled() => break,
                _received = tokio::time::timeout_at(deadline, rx.recv()) => _received,
            };
            match received {
                Ok(Some(ev)) => {
                    events.push(ev);
                    if events.len() >= max { break; }
                    // Take everything that is already waiting instead of
                    // sleeping through it.
                    while events.len() < max {
                        match rx.try_recv() {
                            Ok(event) => events.push(event),
                            Err(_) => break,
                        }
                    }
                    // An actual message should not wait out the batching timer.
                    if events.iter().any(InboxEvent::is_interactive) { break; }
                }
                _ => break,
            }
        }
        events
    }
}
