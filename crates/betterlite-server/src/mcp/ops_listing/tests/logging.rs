#![cfg(test)]
use super::fixtures::Fake;
use crate::mcp::catalog_guard::headers::HeaderSanitizeContext;
use crate::mcp::ops_auth::HeaderInput;
use crate::mcp::ops_listing::error::OperationsError;
use crate::mcp::ops_listing::logging::Disabled;
use crate::mcp::ops_listing::logging::{Counts, RequestData, Sink, SpendLog};
use crate::mcp::ops_listing::{Operations, Request};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::future::{Future, ready};
use std::io;
use std::sync::Mutex;
use std::time::Duration;
use uuid::Uuid;

#[derive(Default)]
struct Capture {
    events: Mutex<Vec<String>>,
    fail_start: bool,
}
#[derive(Deserialize)]
struct Principal {
    user_api_key_user_id: String,
    user_api_key_end_user_id: Option<String>,
}
fn check_metadata(data: &RequestData<'_>) {
    assert_eq!(data.model, "MCP: list_tools");
    assert_eq!(data.call_type, "list_mcp_tools");
    assert_eq!(data.operation, "list_tools");
    assert_eq!(data.source, Some("proxy"));
    assert_eq!(data.requested_servers.unwrap(), &["internal"]);
    assert_eq!(data.tags.unwrap(), &["audit"]);
    assert_eq!(data.headers.len(), 1);
    assert_eq!(data.headers["x-litellm-trace-id"], "from-header");
    assert_eq!(data.input.role, "system");
    assert_eq!(data.input.operation, "list_tools");
    assert_eq!(data.input.requested_servers, data.requested_servers);
}
impl Sink for Capture {
    type State = Uuid;
    type Error = io::Error;
    fn start(&self, data: RequestData<'_>) -> impl Future<Output = Result<Uuid, io::Error>> + Send {
        check_metadata(&data);
        assert!(!data.call_id.is_nil());
        assert!(data.started_at <= chrono::Utc::now());
        if data.auth.is_some() {
            let principal: Principal = serde_json::from_str(
                &serde_json::to_string(&data.principal_metadata["metadata"]).unwrap(),
            )
            .unwrap();
            assert_eq!(principal.user_api_key_user_id, "owner");
            assert_eq!(
                data.user,
                principal
                    .user_api_key_end_user_id
                    .or_else(|| Some("owner".to_owned()))
            );
        } else {
            assert!(data.user.is_none());
            assert!(data.principal_metadata.is_empty());
        }
        self.events
            .lock()
            .unwrap()
            .push(format!("start:{}", data.trace_id.unwrap()));
        if self.fail_start {
            ready(Err(io::Error::other("log initialization failed")))
        } else {
            ready(Ok(data.call_id))
        }
    }
    fn success(
        &self,
        state: Uuid,
        counts: Counts<'_>,
    ) -> impl Future<Output = Result<(), io::Error>> + Send {
        assert!(!state.is_nil());
        assert_eq!(counts.allowed_server_count, 2);
        assert_eq!(counts.tool_count_total, 4);
        assert_eq!(counts.tools.len(), 4);
        assert_eq!(
            counts.per_server_tool_counts,
            BTreeMap::from([("team-one", 2)])
        );
        assert_eq!(counts.per_server_list_outcomes.len(), 1);
        assert_eq!(
            serde_json::to_string(&counts.per_server_list_outcomes).unwrap(),
            r#"{"team-one":{"status":"ok","tool_count":2}}"#
        );
        self.events.lock().unwrap().push("success".to_owned());
        ready(Err(io::Error::other("log delivery failed")))
    }
    fn failure<Policy>(
        &self,
        data: RequestData<'_>,
        error: &OperationsError<Policy>,
        route: &'static str,
    ) -> impl Future<Output = Result<(), io::Error>> + Send
    where
        Policy: StdError + Send + Sync + 'static,
    {
        assert!(data.auth.is_some());
        assert_eq!(route, "/mcp/list_tools");
        assert!(matches!(error, OperationsError::Scope(_)));
        self.events.lock().unwrap().push("failure".to_owned());
        ready(Err(io::Error::other("log delivery failed")))
    }
}
fn caller(end_user: Option<&str>) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(
        serde_json::from_str(&format!(
            r#"{{"user_id":"owner","end_user_id":{}}}"#,
            serde_json::to_string(&end_user).unwrap()
        ))
        .unwrap(),
    ))
    .unwrap()
}
fn request<'call>(
    auth: Option<&'call UserAPIKeyAuth>,
    headers: &'call [(String, SecretString)],
    names: &'call [String],
) -> Request<'call> {
    Request {
        headers: HeaderInput {
            scope: None,
            per_server: None,
            fallback: None,
            oauth: None,
            raw: headers,
            auth,
            diagnostics: None,
        },
        names: Some(names),
        client_ip: None,
        root_path: "",
        proxy_mode: false,
    }
}
fn operations<'call>(
    fake: &Fake,
    sink: Capture,
    trace: Option<&'call str>,
    tags: &'call [String],
) -> Operations<Fake, Fake, Fake, SpendLog<'call, Capture>> {
    let base = Operations {
        source: fake.clone(),
        credentials: fake.clone(),
        access: fake.clone(),
        log: Disabled,
        prefixes: PrefixPolicy::default(),
        timeout: Duration::from_secs(5),
    };
    let log = SpendLog {
        sink,
        source: Some("proxy"),
        trace_id: trace,
        tags: Some(tags),
        header_policy: HeaderSanitizeContext {
            upstream_credential_names: &[],
            identity_header_names: &[],
            custom_key_header_name: None,
            client_side_auth_header_name: "x-mcp-auth",
        },
    };
    Operations {
        source: base.source,
        credentials: base.credentials,
        access: base.access,
        log,
        prefixes: base.prefixes,
        timeout: base.timeout,
    }
}
#[rstest]
#[case::anonymous(false, 500, Some("anonymous"), None, "none")]
#[case::success(false, 200, Some("customer"), Some("explicit"), "success")]
#[case::user_fallback(false, 200, None, None, "success")]
#[case::init_failure(true, 200, None, None, "none")]
#[case::failure_after_init(true, 500, None, None, "failure")]
#[case::failure_after_start(false, 403, Some("customer"), None, "failure")]
#[tokio::test(start_paused = true)]
async fn spend_logs_preserve_listing(
    #[case] fail_start: bool,
    #[case] status: u16,
    #[case] end_user: Option<&str>,
    #[case] trace: Option<&str>,
    #[case] last: &str,
) {
    let mut fake = Fake::default();
    let duplicate = fake.servers.first().unwrap().clone();
    fake.servers.push(duplicate);
    fake.scope_status = status;
    let tags = ["audit".to_owned()];
    let sink = Capture {
        events: Mutex::new(Vec::new()),
        fail_start,
    };
    let engine = operations(&fake, sink, trace, &tags);
    let auth = caller(end_user);
    let headers = [
        ("Authorization".to_owned(), SecretString::from("secret")),
        (
            "X-Litellm-Trace-Id".to_owned(),
            SecretString::from("from-header"),
        ),
    ];
    let names = ["internal".to_owned()];
    let input = request(
        (end_user != Some("anonymous")).then_some(&auth),
        &headers,
        &names,
    );
    let result = engine.tools(&input).await;
    if status == 403 {
        result.unwrap_err();
    } else {
        assert_eq!(
            result.unwrap().tools.len(),
            if status == 200 { 4 } else { 0 }
        );
    }
    let mut expected = vec![format!("start:{}", trace.unwrap_or("from-header"))];
    if last != "none" {
        expected.push(last.to_owned());
    }
    assert_eq!(*engine.log.sink.events.lock().unwrap(), expected);
}
