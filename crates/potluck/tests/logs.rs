//! A shared thread-local log capture, since a process may install only one global subscriber.

use std::cell::RefCell;
use std::sync::{Arc, Mutex, Once};

thread_local! {
    static CAPTURE: RefCell<Option<Arc<Mutex<Vec<u8>>>>> = const { RefCell::new(None) };
}

/// The live watches: a needle and the lines holding it, from any thread.
static WATCHES: Mutex<Vec<(&'static str, WatchedLines)>> = Mutex::new(Vec::new());

type WatchedLines = Arc<Mutex<Vec<String>>>;

/// Writes into the current thread's capture buffer, if it has one, and into every watch whose
/// needle the event holds, and drops the bytes otherwise.
struct ThreadSink;

impl std::io::Write for ThreadSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        CAPTURE.with(|c| {
            if let Some(captured) = &*c.borrow() {
                captured.lock().unwrap().extend_from_slice(buf);
            }
        });
        // The formatter hands over one whole event per write, so a needle is never split.
        let text = String::from_utf8_lossy(buf);
        for (needle, lines) in WATCHES.lock().unwrap().iter() {
            if text.contains(needle) {
                lines.lock().unwrap().push(text.clone().into_owned());
            }
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// One process-wide subscriber rather than a scoped one: with a single dispatcher, tracing caches
// each callsite's interest from whichever thread reaches it first, so a concurrent test with no
// subscriber could silence the events this test reads. The thread-local writer keeps capture
// per test. `try_init` also bridges the `log` crate, as production's does, so dependencies that
// log through `log` (reqwest, hyper, openidconnect) land in the capture too.
fn install_capturing_subscriber() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(|| ThreadSink)
            .try_init()
            .expect("no other global subscriber or logger");
    });
}

/// Runs `f` and returns, as UTF-8, everything logged on this thread meanwhile, at any level.
pub(crate) fn captured_logs(f: impl FnOnce()) -> String {
    install_capturing_subscriber();
    let captured = Arc::new(Mutex::new(Vec::new()));
    CAPTURE.with(|c| *c.borrow_mut() = Some(Arc::clone(&captured)));
    f();
    CAPTURE.with(|c| *c.borrow_mut() = None);
    String::from_utf8(captured.lock().unwrap().clone()).unwrap()
}

/// Collects every event holding `needle`, whichever thread logs it, until dropped. A server
/// logs from its own worker threads, which `captured_logs` never sees; a needle no other test
/// logs keeps parallel tests apart.
pub(crate) struct LogWatch(WatchedLines);

impl LogWatch {
    pub(crate) fn start(needle: &'static str) -> LogWatch {
        install_capturing_subscriber();
        let lines = WatchedLines::default();
        WATCHES.lock().unwrap().push((needle, Arc::clone(&lines)));
        LogWatch(lines)
    }

    pub(crate) fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl Drop for LogWatch {
    fn drop(&mut self) {
        WATCHES
            .lock()
            .unwrap()
            .retain(|(_, lines)| !Arc::ptr_eq(lines, &self.0));
    }
}

#[test]
fn a_closed_database_logs_at_warn_not_error() {
    let text = captured_logs(|| {
        let _ = potluck::api::error::ApiError::from(potluck::db::DbError::Closed);
    });
    assert!(text.contains(" WARN "), "logged at warn: {text}");
    assert!(
        text.contains("the database thread has stopped"),
        "the cause is named: {text}"
    );
    assert!(!text.contains("ERROR"), "no error line: {text}");
}

#[test]
fn shutting_down_an_idle_server_logs_no_error() {
    let text = captured_logs(|| {
        // Current-thread, so the server's own events land in this thread's capture.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let server = crate::common::full_server().await;
            server.running.shutdown().await;
        });
    });
    assert!(
        text.contains("graceful shutdown"),
        "the capture saw the server stop: {text}"
    );
    assert!(!text.contains("ERROR"), "no error line: {text}");
}
