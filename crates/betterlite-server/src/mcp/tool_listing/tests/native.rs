#![cfg(test)]
use super::super::{
    ListingRequest,
    error::Failure,
    fetch::{NativeFetcher, ToolFetcher},
    prepare::prepare,
};
use super::support::{listing, record};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_mcp::client::http_transport::capture::{
    BodyChunks, CapturedBody, ErrorCapture, Exchange,
};
use betterlite_mcp::client::http_transport::send::HttpBase;
use betterlite_mcp::client::sdk_runtime::runtime::SdkRuntime;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::client::sessions::stdio::SDK_SHUTDOWN;
use betterlite_mcp::outbound_credentials::collaborators::BoxFuture;
use betterlite_mcp::request_context::McpContext;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

struct Capture;
impl ErrorCapture for Capture {
    fn capture<'body>(
        &'body self,
        _exchange: Exchange,
        _body: BodyChunks<'body>,
    ) -> BoxFuture<'body, CapturedBody> {
        Box::pin(async {
            CapturedBody {
                retained: Vec::new(),
                preview: String::new(),
            }
        })
    }
}

#[rstest]
#[case::error(false)]
#[case::cancel(true)]
#[tokio::test]
async fn native_failures_propagate(#[case] cancelled: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut server = record("");
    server.fields.url = Some(format!("http://{}/mcp", listener.local_addr().unwrap()));
    drop(listener);
    let service = listing(vec![server.clone()]);
    let client = prepare(
        &service.clients,
        &server,
        &ListingRequest::default(),
        &mut McpContext::default(),
        0,
    )
    .await
    .unwrap();
    let tracker = TaskTracker::new();
    let runtime = SdkRuntime::new(
        HttpBase {
            proxy: Arc::new(
                ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap(),
            ),
            tls: service.clients.settings.tls.clone(),
        },
        Arc::new(Capture),
        tracker.clone(),
        SDK_SHUTDOWN,
    );
    let token = CancellationToken::new();
    if cancelled {
        token.cancel();
    }
    let fetcher = NativeFetcher {
        runtime: Arc::new(runtime),
        tracker: tracker.clone(),
        cancelled: token,
    };
    let result = Box::pin(fetcher.fetch(client, Duration::from_secs(5))).await;
    let error = result.err().unwrap();
    if cancelled {
        assert!(matches!(error, Failure::Session(SessionError::Cancelled)));
    } else {
        assert!(matches!(error, Failure::Session(_)));
    }
    tracker.close();
    tracker.wait().await;
}
