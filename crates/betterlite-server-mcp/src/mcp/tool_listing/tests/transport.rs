#![cfg(test)]
use super::super::error::{Failure, ListingError, map_failure};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::base_builder;
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::client::sessions::stream::StreamFailure;
use betterlite_mcp::faults::list_outcomes::{
    ListCarrier, ListFaultCategory, ServerListFault, list_fault_http_status,
};
use rstest::rstest;
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;

enum TransportFailure {
    Timeout,
    HeadTimeout,
    BodyTimeout,
    Connect,
    Request,
    Body,
    Client,
}

async fn transport_error(kind: TransportFailure) -> McpHttpError {
    let elapsed = timeout(Duration::ZERO, pending::<()>()).await.unwrap_err();
    let client = base_builder().build().unwrap();
    let request_error = HttpError::Request(client.get("://").build().unwrap_err());
    match kind {
        TransportFailure::Timeout => McpHttpError::Timeout(HttpError::Timeout),
        TransportFailure::HeadTimeout => McpHttpError::HeadTimeout(elapsed),
        TransportFailure::BodyTimeout => McpHttpError::BodyTimeout(elapsed),
        TransportFailure::Connect => McpHttpError::Connect(request_error),
        TransportFailure::Request => McpHttpError::Request(request_error),
        TransportFailure::Body => McpHttpError::Body(request_error),
        TransportFailure::Client => McpHttpError::Client(request_error),
    }
}

#[rstest]
#[case::timeout(TransportFailure::Timeout, ListFaultCategory::Timeout, 504)]
#[case::head_timeout(TransportFailure::HeadTimeout, ListFaultCategory::Timeout, 504)]
#[case::body_timeout(TransportFailure::BodyTimeout, ListFaultCategory::Timeout, 504)]
#[case::connect(TransportFailure::Connect, ListFaultCategory::Unreachable, 502)]
#[case::request(TransportFailure::Request, ListFaultCategory::Unreachable, 502)]
#[case::body(TransportFailure::Body, ListFaultCategory::Unreachable, 502)]
#[case::client(TransportFailure::Client, ListFaultCategory::Unreachable, 502)]
#[tokio::test(start_paused = true)]
async fn http_transport_faults(
    #[case] kind: TransportFailure,
    #[case] tag: ListFaultCategory,
    #[case] http_status: u16,
    #[values(false, true)] stream: bool,
) {
    let error = Arc::new(SdkError::Http(Arc::new(transport_error(kind).await)));
    let session = if stream {
        SessionError::Stream(Arc::new(StreamFailure::Http(error)))
    } else {
        SessionError::Runtime(error)
    };
    let ListingError::Failed { carrier, .. } =
        map_failure(Failure::Session(session), "native", false);
    let expected = ServerListFault {
        tag,
        status_code: None,
    };
    assert_eq!(
        carrier,
        ListCarrier::ServerList {
            fault: expected,
            server_name: "native".to_owned(),
        }
    );
    assert_eq!(list_fault_http_status(&expected), http_status);
}
