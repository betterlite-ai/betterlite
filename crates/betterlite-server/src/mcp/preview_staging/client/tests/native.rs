#![cfg(test)]

use super::super::PreviewClient as _;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::ProxyTrust;
use betterlite_mcp::client::http_transport::capture::{
    BodyChunks, CapturedBody, ErrorCapture, Exchange,
};
use betterlite_mcp::client::http_transport::send::HttpBase;
use betterlite_mcp::client::sdk_runtime::handler::ServerRequestHandlers;
use betterlite_mcp::client::sdk_runtime::runtime::SdkRuntime;
use betterlite_mcp::client::sessions::client::{SessionClient, SessionSettings};
use betterlite_mcp::client::sessions::negotiate::{Callbacks, ProtocolVersion};
use betterlite_mcp::client::sessions::stdio::SDK_SHUTDOWN;
use betterlite_mcp::client::sessions::transport::TransportType;
use betterlite_mcp::credentials::{McpAuthType, McpClient};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

struct NoCapture;
impl ErrorCapture for NoCapture {
    fn capture<'body>(
        &'body self,
        _exchange: Exchange,
        _body: BodyChunks<'body>,
    ) -> Pin<Box<dyn Future<Output = CapturedBody> + Send + 'body>> {
        panic!("missing stdio configuration must fail before any transport call")
    }
}

fn client() -> SessionClient<SdkRuntime> {
    let tls = tls_policy();
    let proxy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let runtime = SdkRuntime::new(
        HttpBase {
            tls: tls.clone(),
            proxy,
        },
        Arc::new(NoCapture),
        TaskTracker::new(),
        SDK_SHUTDOWN,
    );
    SessionClient {
        runtime: Arc::new(runtime),
        auth: McpClient::new(
            String::new(),
            McpAuthType::None,
            None,
            None,
            BTreeMap::new(),
            Duration::from_secs(42),
            None,
            None,
        ),
        settings: settings(tls),
        tracker: TaskTracker::new(),
        caller_cancelled: CancellationToken::new(),
        last_initialize_instructions: None,
    }
}

#[tokio::test]
async fn native_client_runs_and_raises() {
    let mut native = client();
    assert_eq!(native.timeout(), Some(Duration::from_secs(42)));
    assert_eq!(
        native.connect().await.unwrap_err().to_string(),
        "stdio_config is required for stdio transport"
    );
    assert_eq!(
        native
            .list_tools(Duration::from_secs(30))
            .await
            .unwrap_err()
            .to_string(),
        "stdio_config is required for stdio transport"
    );
}

fn tls_policy() -> TlsPolicy {
    TlsPolicy {
        verification: Verification::Enabled,
        ca_file: None,
        certificate: None,
        http2: false,
        ecdh_curve: None,
        user_agent: "test-preview".to_owned(),
    }
}

fn settings(tls: TlsPolicy) -> SessionSettings {
    SessionSettings {
        transport_type: TransportType::Stdio,
        stdio: None,
        environment: BTreeMap::new(),
        npm_cache_dir: String::new(),
        tls,
        protocol_version: ProtocolVersion::Auto,
        client_version: "test-preview".to_owned(),
        callbacks: Callbacks::default(),
        handlers: ServerRequestHandlers::default(),
    }
}
