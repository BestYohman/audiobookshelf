//! Work besides the answers, and what has to be complete before the server may stop.
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::{Mutex, MutexGuard};
use tokio::task::{block_in_place, JoinHandle};

/// Held while one item is changed, by a scan, a download, a tool or a new copy of a book
pub static STEP: Mutex<()> = Mutex::const_new(());

static WRITING: AtomicBool = AtomicBool::new(false);
static STOPPING: AtomicBool = AtomicBool::new(false);

/// For what may take a moment, such as a query or a slow drive. Other requests go on in the meantime.
pub fn blocking<T>(f: impl FnOnce() -> T) -> T {
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => block_in_place(f),
        _ => f(),
    }
}

/// Starts work of which every part may take a moment. It goes on if nobody waits for it any more.
pub fn spawn<F>(work: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let mut work = Box::pin(work);
    tokio::spawn(std::future::poll_fn(move |context| blocking(|| work.as_mut().poll(context))))
}

/// Like `STEP`, for work that leaves something broken if it is cut off. The server waits longer for it.
pub struct WriteTurn {
    _step: MutexGuard<'static, ()>,
}

pub async fn write_turn() -> WriteTurn {
    let _step = STEP.lock().await;
    WRITING.store(true, Ordering::Relaxed);
    WriteTurn { _step }
}

impl Drop for WriteTurn {
    fn drop(&mut self) {
        WRITING.store(false, Ordering::Relaxed);
    }
}

pub fn is_stopping() -> bool {
    STOPPING.load(Ordering::Relaxed)
}

/// Waits for what has to be complete, and lets nothing new begin. The tray program waits a little longer than this.
pub async fn stop() {
    STOPPING.store(true, Ordering::Relaxed);
    crate::scan::cancel_all();
    let start = Instant::now();
    loop {
        if let Ok(step) = tokio::time::timeout(Duration::from_millis(500), STEP.lock()).await {
            return std::mem::forget(step);
        }
        let patience = if WRITING.load(Ordering::Relaxed) { 110 } else { 10 };
        if start.elapsed().as_secs() >= patience {
            return crate::warn!("[Server] The server stops before the present book is done");
        }
    }
}
