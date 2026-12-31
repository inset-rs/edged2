//! Single serial background thread for blocking cross-process Accessibility and
//! WindowServer IPC so the UI main thread never stalls on slow applications.

use std::future::Future;
use std::sync::mpsc;

use futures_channel::oneshot;

type Task = Box<dyn FnOnce() + Send + 'static>;

/// Serializes blocking AX/CG work off the main thread. Dropping the worker
/// closes its channel and lets the thread exit cleanly.
pub struct BackgroundWorker {
    tx: mpsc::Sender<Task>,
}

impl BackgroundWorker {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<Task>();
        let _ = std::thread::Builder::new()
            .name("edged-ax".to_owned())
            .spawn(move || {
                while let Ok(task) = rx.recv() {
                    // Isolate panics so a single faulty IPC job never kills the
                    // serial worker thread or strands in-flight flags forever.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(task));
                }
            });
        Self { tx }
    }

    /// Enqueues a blocking job to run serially on the background thread and
    /// resolves with its result on the caller's async executor.
    pub fn run<T: Send + 'static>(
        &self,
        task: impl FnOnce() -> T + Send + 'static,
    ) -> impl Future<Output = Option<T>> + 'static {
        let (send, receive) = oneshot::channel();
        let _ = self.tx.send(Box::new(move || {
            let _ = send.send(task());
        }));
        async move { receive.await.ok() }
    }
}

impl Default for BackgroundWorker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll, Waker};

    use super::*;

    fn block_on<F: Future>(mut fut: F) -> F::Output {
        let mut cx = Context::from_waker(Waker::noop());
        // SAFETY: `fut` is shadowed and never moved after pinning.
        let mut fut = unsafe { Pin::new_unchecked(&mut fut) };
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(out) => return out,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    #[test]
    fn worker_survives_task_panic_and_continues_running_subsequent_jobs() {
        let worker = BackgroundWorker::new();
        let failed: Option<i32> = block_on(worker.run(|| panic!("simulated ipc failure")));
        assert_eq!(failed, None);
        let next = block_on(worker.run(|| 42));
        assert_eq!(next, Some(42));
    }
}
