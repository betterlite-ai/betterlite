use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::rerank_call::AsyncRerankArgs;
use betterlite_core::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use rstest::rstest;

use super::{
    Answer, PATH, error_body, error_param_is_null, error_text, exchange, harness, header, request,
    response,
};
use crate::api::rerank_routes::failure::RerankFailure;
use crate::api::rerank_routes::{RerankHooks, RerankRouting, UserRerank};
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};

const BODY: &str = r#"{"model":"rank","query":"q","documents":["a","b"],"top_n":1,"enable_tag_filtering":true,"user_config":{"model_list":[]}}"#;

#[derive(Default)]
pub(super) struct Users {
    seen: Mutex<Vec<Json>>,
    port: Arc<Port>,
    refusal: Option<UserConfigRefusal>,
}

#[async_trait]
impl UserRouterPorts<dyn UserRerank> for Users {
    async fn for_config(
        &self,
        user_config: Json,
    ) -> Result<Arc<dyn UserRerank>, UserConfigRefusal> {
        self.seen.lock().unwrap().push(user_config);
        if let Some(error) = &self.refusal {
            return Err(error.clone());
        }
        Ok(Arc::<Port>::clone(&self.port))
    }
}

#[derive(Default)]
struct Port(Mutex<Vec<AsyncRerankArgs>>);

#[async_trait]
impl UserRerank for Port {
    async fn arerank(&self, args: AsyncRerankArgs, _caller: &UserAPIKeyAuth) -> Answer {
        self.0.lock().unwrap().push(args);
        Ok(response(BTreeMap::new()))
    }
}

#[async_trait]
impl RerankRouting for Port {
    async fn route(
        &self,
        args: AsyncRerankArgs,
        _admin: bool,
    ) -> Result<RerankResponse, RerankFailure> {
        self.0.lock().unwrap().push(args);
        Ok(response(BTreeMap::new()))
    }
}

#[rstest]
#[case::with_router(true)]
#[case::no_router(false)]
#[tokio::test]
async fn rerank_uses_only_the_request_port(#[case] installed: bool) {
    let mut fixture = harness(Ok(response(BTreeMap::new())), None);
    let users = Arc::new(Users::default());
    let proxy = Arc::new(Port::default());
    fixture.state.user_router = Arc::<Users>::clone(&users);
    if installed {
        fixture.state.router = Some(Arc::<Port>::clone(&proxy));
    }
    let (status, _headers, _bytes) =
        exchange(fixture.state, request(PATH, BODY, Some("call-rank"))).await;
    assert_eq!(status, 200);
    let expected: Json = serde_json::from_str(r#"{"model_list":[]}"#).unwrap();
    assert_eq!(*users.seen.lock().unwrap(), [expected]);
    let calls = users.port.0.lock().unwrap();
    let [args] = calls.as_slice() else {
        panic!("one user rerank expected");
    };
    assert_eq!(args.model, "rank");
    assert_eq!(args.query, "q");
    assert_eq!(args.top_n, Some(1));
    assert_eq!(args.documents.len(), 2);
    assert!(!args.kwargs.contains_key("user_config"));
    assert!(!args.kwargs.contains_key("enable_tag_filtering"));
    assert!(proxy.0.lock().unwrap().is_empty());
    let events = fixture.recorder.events();
    assert!(!events.iter().any(|event| event == "arerank"));
    assert!(
        events
            .iter()
            .any(|event| event == "status:success:call-rank")
    );
}

#[rstest]
#[case::key("api_key")]
#[case::base("api_base")]
#[tokio::test]
async fn request_credentials_keep_the_proxy_branch(#[case] field: &str) {
    let mut fixture = harness(Ok(response(BTreeMap::new())), None);
    let users = Arc::new(Users::default());
    let proxy = Arc::new(Port::default());
    fixture.state.user_router = Arc::<Users>::clone(&users);
    fixture.state.router = Some(Arc::<Port>::clone(&proxy));
    let body = format!(
        r#"{{"model":"rank","query":"q","documents":["a"],"{field}":"","user_config":{{}}}}"#
    );
    let (status, _headers, _bytes) = exchange(fixture.state, request(PATH, &body, None)).await;
    assert_eq!(status, 200);
    assert!(users.seen.lock().unwrap().is_empty());
    let calls = proxy.0.lock().unwrap();
    let [args] = calls.as_slice() else {
        panic!("one proxy rerank expected");
    };
    assert!(args.kwargs.contains_key("user_config"));
    assert!(args.kwargs.contains_key(field));
}

struct Rewrite;

#[async_trait]
impl RerankHooks for Rewrite {
    async fn pre_call_hook(
        &self,
        _: &UserAPIKeyAuth,
        mut data: RequestData,
        _: CallType,
    ) -> Result<RequestData, ProxyHookError> {
        assert!(data.contains_key("user_config"));
        data.insert("user_config".to_owned(), Json::Object(RequestData::new()));
        data.shift_remove("api_key");
        Ok(data)
    }

    async fn post_call_failure_hook(
        &self,
        _: &UserAPIKeyAuth,
        data: &RequestData,
        failure: &RerankFailure,
    ) -> Option<HttpException> {
        assert!(!data.contains_key("user_config"));
        assert!(failure.error_type.is_some());
        None
    }

    async fn update_request_status(&self, _: &str, _: RequestStatus) {}
}

#[tokio::test]
async fn the_hook_can_change_the_route_and_config() {
    let mut fixture = harness(Ok(response(BTreeMap::new())), None);
    let users = Arc::new(Users::default());
    fixture.state.hooks = Arc::new(Rewrite);
    fixture.state.user_router = Arc::<Users>::clone(&users);
    let body =
        r#"{"model":"rank","query":"q","documents":["a"],"api_key":"key","user_config":false}"#;
    let (status, _headers, _bytes) = exchange(fixture.state, request(PATH, body, None)).await;
    assert_eq!(status, 200);
    assert_eq!(
        *users.seen.lock().unwrap(),
        [Json::Object(RequestData::new())]
    );
}

#[rstest]
#[case::invalid(UserConfigRefusal::Invalid { message: "bad list".to_owned(), param: Some("search_tools".to_owned()) }, "invalid_request_error")]
#[case::build(UserConfigRefusal::Build("no router".to_owned()), "internal_server_error")]
#[tokio::test]
async fn refusal_runs_failure_hook(#[case] refusal: UserConfigRefusal, #[case] kind: &str) {
    let mut fixture = harness(Ok(response(BTreeMap::new())), None);
    fixture.state.user_router = Arc::new(Users {
        refusal: Some(refusal.clone()),
        seen: Mutex::new(Vec::new()),
        port: Arc::new(Port::default()),
    });
    let (status, headers, bytes) =
        exchange(fixture.state, request(PATH, BODY, Some("failed"))).await;
    let error = error_body(&bytes);
    assert_eq!(status, refusal.status());
    assert_eq!(error_text(&error, "type"), kind);
    assert_eq!(error_text(&error, "code"), refusal.status().to_string());
    assert_eq!(error_text(&error, "message"), refusal.to_string());
    assert_eq!(
        header(&headers, "x-litellm-call-id").as_deref(),
        Some("failed")
    );
    match refusal {
        UserConfigRefusal::Invalid { .. } => {
            assert_eq!(error_text(&error, "param"), "search_tools");
        }
        UserConfigRefusal::Build(_) => assert!(error_param_is_null(&error)),
    }
    let events = fixture.recorder.events();
    assert!(events.contains(&format!("failure:{refusal}")));
    assert!(
        !events
            .iter()
            .any(|event| event.starts_with("status:") || event == "arerank")
    );
}

#[tokio::test]
async fn the_mock_gate_precedes_the_user_router() {
    let fixture = harness(Ok(response(BTreeMap::new())), None);
    let body = r#"{"model":"rank","query":"q","documents":["a"],"mock_delay":0,"user_config":{}}"#;
    let (status, _headers, bytes) =
        exchange(fixture.state.clone(), request(PATH, body, None)).await;
    assert_eq!(status, 400);
    assert!(error_text(&error_body(&bytes), "message").contains("mock_delay"));
    let mut enabled = fixture.state;
    enabled.mock_allowed = true;
    let (accepted, _response_headers, _bytes) = exchange(enabled, request(PATH, body, None)).await;
    assert_eq!(accepted, 200);
}
