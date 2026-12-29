//! One single-threaded Tokio runtime per worker thread.
//!
//! A connection stays on the worker it was assigned to, so its reads, writes,
//! pooled upstream connections, and cached files never cross threads. New
//! connections are handed out round-robin, which keeps workers evenly loaded.

use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::sync::oneshot;

/// How often idle per-worker resources are released.
const SWEEP_INTERVAL: Duration = Duration::from_secs(5);

/// Handles to the worker runtimes. Dropping the pool stops every worker.
pub struct WorkerPool {
    handles: Vec<Handle>,
    next: AtomicUsize,
    /// Dropping a sender ends its worker thread.
    _stop: Vec<oneshot::Sender<()>>,
}

impl WorkerPool {
    pub fn start(count: usize) -> io::Result<Self> {
        let count = count.max(1);
        let mut handles = Vec::with_capacity(count);
        let mut stops = Vec::with_capacity(count);
        for index in 0..count {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .max_blocking_threads((512 / count).max(16))
                .build()?;
            handles.push(runtime.handle().clone());
            let (stop_tx, stop_rx) = oneshot::channel::<()>();
            stops.push(stop_tx);
            std::thread::Builder::new()
                .name(format!("nero-worker-{index}"))
                .spawn(move || {
                    runtime.block_on(run(stop_rx));
                    // Never wait for blocking file operations on shutdown.
                    runtime.shutdown_background();
                })?;
        }
        Ok(WorkerPool {
            handles,
            next: AtomicUsize::new(0),
            _stop: stops,
        })
    }

    /// The runtime for the next connection.
    pub fn next(&self) -> &Handle {
        let index = self.next.fetch_add(1, Ordering::Relaxed);
        &self.handles[index % self.handles.len()]
    }
}

async fn run(mut stop: oneshot::Receiver<()>) {
    loop {
        tokio::select! {
            _ = &mut stop => break,
            () = tokio::time::sleep(SWEEP_INTERVAL) => {
                #[cfg(target_os = "linux")]
                {
                    crate::file_cache::sweep();
                    crate::fast_proxy::sweep();
                }
            }
        }
    }
    #[cfg(target_os = "linux")]
    crate::fast_proxy::clear();
}
