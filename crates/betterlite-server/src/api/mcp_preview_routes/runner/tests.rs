#![cfg(test)]

use super::{ClientFactory, Operation, Reply, Runner as _, TemporaryRunner, operate};
use crate::mcp::preview_staging::client::PreviewClient;
use betterlite_config::sections::mcp_tool_helpers::Settings;
use betterlite_mcp::client::cleanup::failure::Failure;
use betterlite_mcp::mcp_preview::prepare::{Headers, PreparedPreview};
use betterlite_mcp::mcp_preview::timeouts::Timeouts;
use betterlite_mcp::mcp_preview::{Outcome, PreviewRequest};
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_prompts::arguments::json::Object;
use rstest::rstest;
use std::future::{Future, ready};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, sleep};

fn timeouts() -> Timeouts {
    Timeouts::try_from(&Settings::default()).unwrap()
}

struct FakeClient {
    timeout: Option<Duration>,
    delay: Duration,
    connects: usize,
}
impl PreviewClient for FakeClient {
    type Error = io::Error;
    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }
    fn connect(&mut self) -> impl Future<Output = Result<(), Self::Error>> {
        self.connects = self.connects.checked_add(1).unwrap();
        ready(Ok(()))
    }
    async fn list_tools(&mut self, listing: Duration) -> Result<Vec<McpTool>, Self::Error> {
        assert_eq!(listing, Duration::from_secs(30));
        sleep(self.delay).await;
        Ok(vec![McpTool {
            name: "test-tool".to_owned(),
            description: None,
            input_schema: Some(Object::new()),
            extra: Object::new(),
        }])
    }
}

#[rstest]
#[case::absent(None, 60)]
#[case::zero(Some(0), 60)]
#[case::short(Some(1), 30)]
#[case::long(Some(90), 90)]
#[tokio::test(start_paused = true)]
async fn deadline_and_float_message(#[case] client_timeout: Option<u64>, #[case] deadline: u64) {
    let mut client = FakeClient {
        timeout: client_timeout.map(Duration::from_secs),
        delay: Duration::from_secs(200),
        connects: 0,
    };
    let started = Instant::now();
    let result = operate(&mut client, Operation::Tools, timeouts())
        .await
        .unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(deadline));
    let Reply::Error(error) = result else {
        panic!("a slow listing times out");
    };
    assert_eq!(error.status, "error");
    assert!(error.error);
    assert_eq!(
        error.message,
        format!(
            "Timed out listing tools after {deadline}.0 seconds. The MCP server may be responding slowly or paginating excessively."
        )
    );
    assert_eq!(client.connects, 0);
}

#[tokio::test(start_paused = true)]
async fn slow_page_and_wire_aliases() {
    let mut client = FakeClient {
        timeout: Some(Duration::from_secs(90)),
        delay: Duration::from_secs(31),
        connects: 0,
    };
    let result = operate(&mut client, Operation::Tools, timeouts())
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_string(&result).unwrap(),
        r#"{"tools":[{"name":"test-tool","description":null,"inputSchema":{}}],"error":null,"message":"Successfully retrieved tools"}"#
    );
    assert_eq!(client.connects, 0);
}

#[tokio::test]
async fn connection_opens_session() {
    let mut client = FakeClient {
        timeout: None,
        delay: Duration::ZERO,
        connects: 0,
    };
    let result = operate(&mut client, Operation::Connection, timeouts())
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_string(&result).unwrap(),
        r#"{"status":"ok"}"#
    );
    assert_eq!(client.connects, 1);
}

struct TestFactory(bool);
impl ClientFactory for TestFactory {
    type Client = FakeClient;
    fn create(
        &self,
        request: PreparedPreview,
    ) -> impl Future<Output = Result<Self::Client, Failure<io::Error>>> {
        assert_eq!(
            request.server.fields.url.as_deref(),
            Some("https://test-host")
        );
        if self.0 {
            return ready(Err(Failure::Error(Arc::new(io::Error::from(
                io::ErrorKind::ConnectionRefused,
            )))));
        }
        ready(Ok(FakeClient {
            timeout: None,
            delay: Duration::ZERO,
            connects: 0,
        }))
    }
}

#[rstest]
#[case::refused(true)]
#[case::connected(false)]
#[tokio::test]
async fn native_runner_classifies_errors(#[case] refuse: bool) {
    let runner = TemporaryRunner {
        factory: TestFactory(refuse),
        timeouts: timeouts(),
    };
    let request = PreviewRequest {
        server: serde_json::from_str(r#"{"url":"https://test-host"}"#).unwrap(),
        mcp_auth_header: None,
        oauth2_headers: Headers::new(),
        raw_headers: Headers::new(),
    };
    let response = runner.run(request, Operation::Connection).await.unwrap();
    if !refuse {
        assert_eq!(
            serde_json::to_string(&response).unwrap(),
            r#"{"status":"ok"}"#
        );
        return;
    }
    let Outcome::Error(error) = response else {
        panic!("connection failure is classified");
    };
    assert!(error.message.contains("the server is unreachable"));
    assert_eq!(error.status, "error");
    assert!(error.error);
}
