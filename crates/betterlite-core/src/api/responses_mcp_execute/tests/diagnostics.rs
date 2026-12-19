#![cfg(test)]

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_models::decisions::Json;
use futures_executor::block_on;
use rstest::rstest;
use tracing::subscriber::with_default;
use tracing::{Level, Subscriber};

use crate::api::responses_mcp_execute::ResponsesMcpExecuteInput;
use crate::api::responses_mcp_tool_selection::McpToolCall;

use super::fixtures::{Fault, context, headers, scripted};

struct Output(Arc<Mutex<Vec<u8>>>);

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_poisoned| io::Error::other("diagnostic buffer is poisoned"))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[rstest]
#[case::missing_name(Fault::NoLogger, "WARN", "Tool call missing name")]
#[case::initialization(Fault::Initialize, "DEBUG", "Failed to initialize logging")]
#[case::failure_logging(Fault::FailureHook, "ERROR", "Failed to log MCP tool call failure")]
#[case::guardrail(Fault::Guardrail, "ERROR", "GuardrailRaisedException in MCP tool call")]
#[case::pii(Fault::Pii, "ERROR", "BlockedPiiEntityError in MCP tool call")]
#[case::http(Fault::FailureHook, "ERROR", "HTTPException in MCP tool call")]
#[case::ordinary_failure(Fault::Transport, "ERROR", "Error executing MCP tool call")]
#[tokio::test]
async fn diagnostics_keep_levels_without_secrets(
    #[case] fault: Fault,
    #[case] level: &str,
    #[case] message: &str,
) {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let subscriber = capture(&buffer);
    let mut backend = scripted(r#"{"content":[]}"#);
    backend.fault = fault;
    backend.denied = fault == Fault::FailureHook;
    let mut auth = context();
    auth.auth = Some(UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap());
    let mut fields = BTreeMap::from([(
        "arguments".to_owned(),
        Json::Text("secret-value".to_owned()),
    )]);
    if fault != Fault::NoLogger {
        fields.insert("name".to_owned(), Json::Text("tool".to_owned()));
    }
    let map = BTreeMap::from([("tool".to_owned(), "server".to_owned())]);
    let calls = [McpToolCall::Fields(fields)];
    let input = ResponsesMcpExecuteInput {
        tool_server_map: &map,
        tool_calls: &calls,
        headers: &headers(),
        context: &auth,
    };
    with_default(subscriber, || block_on(backend.service().execute(&input))).unwrap();
    let log = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
    assert!(log.contains(level));
    assert!(log.contains(message));
    assert!(!log.contains("secret-value"));
    assert_eq!(
        log.contains("Failed to log MCP tool call failure"),
        fault == Fault::FailureHook
    );
    assert_eq!(
        log.contains("Error executing MCP tool call"),
        fault == Fault::Transport
    );
}

fn capture(buffer: &Arc<Mutex<Vec<u8>>>) -> impl Subscriber {
    let writer = Arc::clone(buffer);
    tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(Level::DEBUG)
        .with_writer(move || Output(Arc::clone(&writer)))
        .finish()
}
