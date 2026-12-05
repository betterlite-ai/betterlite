#![cfg(test)]

use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};

use thiserror::Error;
use tracing::Level;
use tracing::subscriber::with_default;
use tracing_subscriber::fmt;

use crate::vertex_dispatch::error::warn_rejection;

#[derive(Debug, Error)]
#[error("the outer refusal")]
struct Outer(#[source] Inner);

#[derive(Debug, Error)]
#[error("the inner cause")]
struct Inner;

#[derive(Clone)]
struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl Write for LogWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn warn_log<T, F>(run: F) -> (T, String)
where
    F: FnOnce() -> T,
{
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let writer = LogWriter(Arc::clone(&bytes));
    let subscriber = fmt()
        .with_max_level(Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let result = with_default(subscriber, run);
    let text = String::from_utf8(bytes.lock().unwrap_or_else(PoisonError::into_inner).clone())
        .expect("the log is text");
    (result, text)
}

// the client sees only the Display text, so the warning keeps the cause and its whole source chain
#[test]
fn a_rejection_logs_the_cause_and_its_source_chain() {
    let (_, log) = warn_log(|| warn_rejection(&Outer(Inner)));
    assert!(log.contains("the vertex dispatch rejected the call"));
    assert!(log.contains("the outer refusal: the inner cause"));
}
