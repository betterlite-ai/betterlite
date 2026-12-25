#![cfg(test)]

use std::collections::BTreeMap;
use std::future::IntoFuture as _;
use std::sync::Arc;

use axum::Router;
use axum::http::HeaderMap;
use axum::routing::post;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::pillar_error::PillarBuildError;
use betterlite_guardrails::pillar_runtime::error::PillarRuntimeError;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::tests::test_ports::ports;
use crate::guardrail_dispatch::tests::{caller, install, runtime};
use crate::guardrails::callback_caps::traits::HookOverrides;

const PARAMS: &str = r#"{"guardrail":"pillar","mode":["pre_call","during_call","post_call"],"default_on":true,"on_flagged_action":"block"}"#;

async fn held(base: &str) -> LiveGuardrail {
    let mut settings = ports();
    settings.environment = Arc::new(BTreeMap::from([
        ("PILLAR_API_KEY".to_owned(), "env-key".to_owned()),
        ("PILLAR_API_BASE".to_owned(), base.to_owned()),
    ]));
    let (installed, store) = runtime(settings);
    install(&installed, "scan", PARAMS).await;
    let callback = {
        let handler = installed.handler().read().await;
        installed
            .registry()
            .get_initialized_guardrail_callback(&handler, "guard-scan")
            .unwrap()
    };

    assert!(matches!(
        LiveGuardrail::build(&callback, &ports()).await,
        Err(ClassBuildError::Pillar(PillarBuildError::Runtime(error)))
            if matches!(*error, PillarRuntimeError::MissingApiKey)
    ));
    LiveGuardrail::build(&callback, &store.ports).await.unwrap()
}

#[tokio::test]
async fn held_pillar_blocks_pre_call() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let live = held(&format!("http://{}", listener.local_addr().unwrap())).await;
    let app = Router::new().route(
        "/api/v1/protect",
        post(|headers: HeaderMap| async move {
            assert_context(&headers);
            r#"{"flagged":true}"#
        }),
    );
    let mut server = JoinSet::new();
    server.spawn(axum::serve(listener, app).into_future());
    let LiveGuardrail::Vendor(hook) = &live else {
        panic!("expected vendor hook");
    };
    assert_eq!(hook.class_name(), "PillarGuardrail");
    let mut expected = HookOverrides::default();
    expected.request.pre_call = true;
    expected.request.moderation = true;
    expected.post_call.success = true;
    assert_eq!(live.overrides(), expected);
    let fields = serde_json::from_str(r#"{
        "user_id":"tester", "user_email":"test@example.com", "team_id":"ops", "team_alias":"support",
        "key_name":"example", "key_alias":"alias", "org_id":"account"
    }"#).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let mut data = serde_json::from_str(r#"{"messages":[{"content":"bad"}]}"#).unwrap();
    let failure = live
        .pre_call(&key, &mut data, "completion")
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
    server.shutdown().await;
}

#[tokio::test]
async fn records_on_successful_hooks() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let live = held(&format!("http://{}", listener.local_addr().unwrap())).await;
    let app = Router::new().route("/api/v1/protect", post(|| async { r#"{"flagged":false}"# }));
    let mut server = JoinSet::new();
    server.spawn(axum::serve(listener, app).into_future());
    let request: Object = serde_json::from_str(r#"{"messages":[{"content":"ok"}]}"#).unwrap();
    let mut data = request.clone();
    let outcome = live
        .pre_call(&caller(), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(outcome, PreCallOutcome::Data(data.clone()));
    let recorded: GuardrailValue = serde_json::from_str(r#"["guard-scan"]"#).unwrap();
    assert_recorded(&data, &recorded);
    let mut during = request.clone();
    live.moderation(None, &mut during, "completion")
        .await
        .unwrap();
    assert_eq!(during, data);
    let mut original = request;
    let mut response: GuardrailValue =
        serde_json::from_str(r#"{"choices":[{"message":{"content":"yes"}}]}"#).unwrap();
    let result = live
        .post_call_success(None, &mut original, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(result, Some(response));
    assert_recorded(&original, &recorded);
    server.shutdown().await;
}

fn assert_recorded(data: &Object, expected: &GuardrailValue) {
    let Some(GuardrailValue::Object(bucket)) = data.get("metadata") else {
        panic!("no metadata");
    };
    assert_eq!(bucket.get("applied_guardrails"), Some(expected));
}

fn assert_context(headers: &HeaderMap) {
    assert_eq!(headers.get("authorization").unwrap(), "Bearer env-key");
    assert_eq!(headers.get("x-litellm-key-name").unwrap(), "example");
    assert_eq!(headers.get("x-litellm-key-alias").unwrap(), "alias");
    assert_eq!(headers.get("x-litellm-user-id").unwrap(), "tester");
    assert_eq!(
        headers.get("x-litellm-user-email").unwrap(),
        "test@example.com"
    );
    assert_eq!(headers.get("x-litellm-team-id").unwrap(), "ops");
    assert_eq!(headers.get("x-litellm-team-name").unwrap(), "support");
    assert_eq!(headers.get("x-litellm-org-id").unwrap(), "account");
}
