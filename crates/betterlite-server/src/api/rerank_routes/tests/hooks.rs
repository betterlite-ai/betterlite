use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::auth_context::AuthContext;
use tokio_util::task::TaskTracker;

use crate::api::rerank_routes::{RerankHooks as _, failure::RerankFailure};
use crate::app::inference::handler_hooks::HandlerHooks;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::testing::proxy_logging;

use super::{
    BODY, PATH, Reject, error_body, error_text, exchange, exchange_as, harness, request, response,
};

fn virtual_caller() -> AuthContext {
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"api_key":"sk-virtual","user_id":"user-1"}"#)
            .expect("the key fields");
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("a key record");
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::ServiceAccount,
            subject: String::new(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey(Some(key)),
        },
    }
}

#[tokio::test]
async fn a_virtual_key_runs_prepare_pre_call_and_arerank_in_order() {
    let fixture = harness(Ok(response(BTreeMap::new())), None);
    let (status, _headers, _bytes) =
        exchange_as(fixture.state, request(PATH, BODY, None), virtual_caller()).await;
    assert_eq!(status, 200);
    let events = fixture.recorder.events();
    let prepare = events
        .iter()
        .position(|event| event == "prepare")
        .expect("prepared");
    let pre_call = events
        .iter()
        .position(|event| event.starts_with("pre_call:Rerank:"))
        .expect("the pre-call hook ran");
    let dispatch = events
        .iter()
        .position(|event| event == "arerank")
        .expect("dispatched");
    assert!(prepare < pre_call && pre_call < dispatch, "{events:?}");
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("status:success:"))
    );
    assert!(events.contains(&String::from("pre_call:Rerank:user-1")));
}

#[tokio::test]
async fn a_rejecting_hook_prevents_dispatch_and_invokes_failure_logging() {
    let fixture = harness(
        Ok(response(BTreeMap::new())),
        Some(Reject::Http(400, String::from("blocked"))),
    );
    let (status, _headers, bytes) = exchange(fixture.state, request(PATH, BODY, None)).await;
    assert_eq!(status, 400);
    assert_eq!(error_text(&error_body(&bytes), "message"), "400: blocked");
    let events = fixture.recorder.events();
    assert!(!events.iter().any(|event| event == "arerank"));
    assert_eq!(
        events
            .iter()
            .filter(|event| event.starts_with("failure:"))
            .count(),
        1
    );
    assert!(!events.iter().any(|event| event.starts_with("status:")));
}

#[tokio::test]
async fn the_default_hooks_pass_the_failure_through() {
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).expect("a key record");
    let failure = RerankFailure::internal(&String::from("sentinel"));
    let test = proxy_logging().unwrap();
    let adapter = HandlerHooks {
        logging: Arc::clone(&test.logging),
        tasks: TaskTracker::new(),
    };
    let answer = adapter
        .post_call_failure_hook(&key, &RequestData::new(), &failure)
        .await;
    assert!(answer.is_none());
    assert_eq!(test.hooks.calls().failures, 1);
    assert_eq!(
        test.hooks.handed_failures()[0].error,
        ProxyHookError::Other(String::from("sentinel"))
    );
}
