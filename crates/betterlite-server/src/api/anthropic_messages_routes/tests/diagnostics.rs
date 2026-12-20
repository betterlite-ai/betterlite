use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use crate::api::anthropic_messages_routes::errors::diagnostics::{
    MessagesDiagnostics as _, TracingDiagnostics,
};

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    fn capture() -> (Self, DefaultGuard) {
        let logs = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.clone())
            .finish();
        (logs, set_default(subscriber))
    }

    fn text(&self) -> String {
        String::from_utf8(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
        .expect("the captured logs are UTF-8")
    }
}

impl io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Logs {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

#[test]
fn an_exception_logs_the_call_id_and_message_at_error() {
    let (logs, guard) = Logs::capture();
    TracingDiagnostics.log_exception(Some("call_fixed"), "boom", false);
    drop(guard);
    let text = logs.text();
    assert!(
        text.contains(
            "litellm.proxy.proxy_server._handle_llm_api_exception(): Exception occured - litellm_call_id=call_fixed - boom"
        ),
        "the log line was {text}"
    );
}

#[test]
fn a_missing_call_id_logs_python_none() {
    let (logs, guard) = Logs::capture();
    TracingDiagnostics.log_exception(None, "boom", false);
    drop(guard);
    assert!(
        logs.text()
            .contains("Exception occured - litellm_call_id=None - boom")
    );
}

#[test]
fn a_disconnect_logs_at_info_without_the_exception_line() {
    let (logs, guard) = Logs::capture();
    TracingDiagnostics.log_exception(Some("call_fixed"), "boom", true);
    drop(guard);
    let text = logs.text();
    assert!(
        text.contains(
            "litellm.proxy.proxy_server._handle_llm_api_exception(): client disconnected, upstream LLM request cancelled - litellm_call_id=call_fixed"
        ),
        "the log line was {text}"
    );
    assert!(!text.contains("Exception occured"));
}
