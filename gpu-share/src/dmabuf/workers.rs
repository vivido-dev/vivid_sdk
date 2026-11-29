//! Process shutdown coordination for DMA-BUF export and retirement threads.

use std::{
    io,
    sync::{Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

struct Workers {
    live: Mutex<usize>,
    changed: Condvar,
}

static WORKERS: Workers = Workers {
    live: Mutex::new(0),
    changed: Condvar::new(),
};

struct Active(&'static Workers);

impl Drop for Active {
    fn drop(&mut self) {
        *self.0.live.lock().expect("DMA-BUF worker count poisoned") -= 1;
        self.0.changed.notify_all();
    }
}

impl Workers {
    fn spawn(&'static self, name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<()> {
        *self.live.lock().expect("DMA-BUF worker count poisoned") += 1;
        let active = Active(self);
        thread::Builder::new().name(name.into()).spawn(move || {
            let _active = active;
            run();
        })?;
        Ok(())
    }

    fn wait(&self, timeout: Duration) -> usize {
        let start = Instant::now();
        let mut live = self.live.lock().expect("DMA-BUF worker count poisoned");
        while *live != 0 {
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                break;
            }
            live = self
                .changed
                .wait_timeout(live, remaining)
                .expect("DMA-BUF worker count poisoned")
                .0;
        }
        *live
    }
}

/// Runs DMA-BUF work off render threads and tracks it through GPU resource destruction.
///
/// # Errors
/// Returns the operating system error if the worker cannot be started.
#[doc(hidden)]
pub fn spawn_worker(name: &str, run: impl FnOnce() + Send + 'static) -> io::Result<()> {
    WORKERS.spawn(name, run)
}

/// Waits for DMA-BUF workers to release their devices before process exit handlers run.
/// Call after closing panes and retiring their runtime workers. Returns the number
/// of DMA-BUF workers still active at the deadline.
pub fn wait_for_workers(timeout: Duration) -> usize {
    WORKERS.wait(timeout)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn shutdown_waits_for_worker_resources() {
        static LOCAL: Workers = Workers {
            live: Mutex::new(0),
            changed: Condvar::new(),
        };
        let (done, cleaned_up) = mpsc::channel::<()>();
        let mut stops = Vec::new();
        for name in ["producer-test", "consumer-test"] {
            let (stop, stopped) = mpsc::channel::<()>();
            stops.push(stop);
            let done = done.clone();
            LOCAL
                .spawn(name, move || {
                    let _ = stopped.recv();
                    let _ = done.send(());
                })
                .unwrap();
        }
        assert_eq!(LOCAL.wait(Duration::ZERO), 2);
        drop(stops);
        assert_eq!(LOCAL.wait(Duration::from_secs(5)), 0);
        assert_eq!(cleaned_up.try_iter().count(), 2);
    }
}
