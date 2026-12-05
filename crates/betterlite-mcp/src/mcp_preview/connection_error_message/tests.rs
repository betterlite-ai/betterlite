#![cfg(test)]

use std::error::Error;
use std::fmt::{Display, Formatter};
use std::io;
use std::sync::Arc;
use std::time::Duration;

use rmcp::ServiceError;
use rstest::rstest;
use uuid::Uuid;

use super::connection_error_message;
use crate::client::cleanup::failure::{ErrorContext, Failure, ReadTimeout};
use crate::client::sdk_runtime::convert::request_error;
use crate::client::sdk_transport::error::SdkError;
use crate::client::sessions::error::{McpFailure, SessionError};
use crate::mcp_preview::Cancelled;
use crate::mcp_preview::known_connection_error_message::known_connection_error_message;

#[test]
fn unknown_connection_has_reference_without_secrets() {
    let reference = Uuid::from_u128(123);
    let message = connection_error_message(
        &io::Error::other("secret upstream"),
        None,
        Duration::from_secs(30),
        reference,
    );
    assert!(message.contains(&reference.simple().to_string()));
    assert!(message.contains("administrator"));
    assert!(!message.contains("secret"));
}

#[rstest]
#[case::unreachable(io::ErrorKind::ConnectionRefused, "unreachable")]
#[case::interrupted(io::ErrorKind::ConnectionReset, "interrupted")]
#[case::broken_pipe(io::ErrorKind::BrokenPipe, "interrupted")]
#[case::timeout(io::ErrorKind::TimedOut, "timed out")]
fn known_network_failures(#[case] kind: io::ErrorKind, #[case] phrase: &str) {
    let message = connection_error_message(
        &io::Error::new(kind, "private upstream"),
        None,
        Duration::from_secs(30),
        Uuid::nil(),
    );
    assert!(message.contains(phrase));
    assert!(!message.contains("private"));
    assert!(!message.contains("reference"));
}

#[rstest]
#[case::parse(-32700, "secret", "invalid MCP response")]
#[case::parse_prefix(42, "Failed to parse secret", "invalid MCP response")]
#[case::content(42, "Unexpected content type: secret", "unsupported content type")]
#[case::closed(-32000, "Connection closed", "closed before")]
#[case::closed_wrong_text(-32000, "secret", "JSON-RPC code -32000")]
#[case::closed_wrong_code(-32001, "Connection closed", "JSON-RPC code -32001")]
#[case::terminated(32600, "Session terminated", "session was terminated")]
#[case::wrong_sign(-32600, "Session terminated", "JSON-RPC code -32600")]
#[case::wrong_text(32600, "secret", "JSON-RPC code 32600")]
#[case::other(1234, "secret", "JSON-RPC code 1234")]
fn known_protocol_failures(#[case] code: i32, #[case] text: &str, #[case] phrase: &str) {
    let error = McpFailure {
        code,
        message: text.to_owned(),
        context: None,
    };
    let message = connection_error_message(&error, None, Duration::from_secs(4), Uuid::nil());
    assert!(message.contains(phrase));
    assert!(!message.contains("secret"));
}

#[rstest]
#[case::elapsed(-32001, Some(ErrorContext::Timeout), "within 4s")]
#[case::relayed(-32001, None, "JSON-RPC code -32001")]
#[case::different_context(-32001, Some(ErrorContext::Other), "JSON-RPC code -32001")]
#[case::different_code(-32000, Some(ErrorContext::Timeout), "JSON-RPC code -32000")]
fn protocol_timeout_requires_context(
    #[case] code: i32,
    #[case] context: Option<ErrorContext>,
    #[case] expected: &str,
) {
    let failure = McpFailure {
        code,
        message: "private".to_owned(),
        context,
    };
    let message = known_connection_error_message(
        &failure,
        Some("https://user:pass@host.test/private?key=secret#token"),
        Duration::from_secs(4),
    )
    .unwrap();
    assert!(message.contains(expected));
    assert!(!message.contains("private"));
    assert!(!message.contains("secret"));
    assert!(!message.contains("pass@"));
}

#[test]
fn searches_all_group_members_and_sources() {
    let failure = Failure::Group(vec![
        Failure::Error(Arc::new(io::Error::other("unknown"))),
        Failure::Group(vec![Failure::Error(Arc::new(io::Error::other(
            io::Error::new(io::ErrorKind::ConnectionRefused, "hidden"),
        )))]),
    ]);
    let result = super::describe_failure(
        &failure,
        None,
        (Duration::from_secs(30), Duration::from_secs(60)),
        Uuid::nil(),
    )
    .unwrap();
    assert!(result.message.contains("unreachable"));
}

#[rstest]
#[case::elapsed(ReadTimeout { message: "private".to_owned() }, true)]
#[case::wrapped(SessionError::<SdkError>::ReadTimeout(ReadTimeout { message: "private".to_owned() }), true)]
#[case::service(ServiceError::Timeout { timeout: Duration::ZERO }, true)]
#[case::protocol(McpFailure { code: -32001, message: String::new(), context: Some(ErrorContext::Timeout) }, true)]
#[case::relayed(McpFailure { code: -32001, message: String::new(), context: None }, false)]
#[case::other_code(McpFailure { code: -32000, message: String::new(), context: Some(ErrorContext::Timeout) }, false)]
#[case::unknown(io::Error::other("private"), false)]
#[case::sdk(request_error("tools/list", ServiceError::Timeout { timeout: Duration::ZERO }), true)]
fn read_timeout_detection<Source: Error + 'static>(#[case] source: Source, #[case] expected: bool) {
    assert_eq!(super::traversal::is_read_timeout(&source), expected);
}

#[rstest]
#[case::session(SessionError::<SdkError>::Cancelled)]
#[case::service(ServiceError::Cancelled { reason: Some("secret".to_owned()) })]
#[case::wrapped(SdkError::Service(ServiceError::Cancelled { reason: None }))]
fn cancellation_propagates<Source: Error + 'static>(#[case] source: Source) {
    let failure = Failure::Error(Arc::new(source));
    assert_eq!(
        super::describe_failure(
            &failure,
            None,
            (Duration::ZERO, Duration::ZERO),
            Uuid::nil()
        ),
        Err(Cancelled)
    );
}

#[derive(Debug)]
struct Cycle;
impl Display for Cycle {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("cycle")
    }
}
impl Error for Cycle {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self)
    }
}
#[test]
fn cyclic_error_sources_terminate() {
    assert_eq!(super::traversal::causes(&Cycle).count(), 1);
}
