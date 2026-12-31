use secrecy::SecretString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Extension;
use axum::http::{HeaderValue, Request, StatusCode};
use axum::routing::{get, post};
use betterlite_auth::auth_errors::request_state::{BodyReadError, BodySource as _, DeferredBody};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::ParentOtelSpan;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, TimeZone as _, Utc};
use rstest::rstest;
use tower::ServiceExt as _;

use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::failures::stage_failure_response;
use crate::routes;
use crate::state::ServerState;
use crate::state::auth_errors::AuthFailureHook;
use crate::virtual_key_auth::intake::Received;
use crate::virtual_key_auth::intake::Source;
use crate::virtual_key_auth::lifecycle;
use crate::virtual_key_auth::pipeline::deny;
use crate::virtual_key_auth::ports::{
    AuthScopes, CustomAuth, IdentitySeal, PostCustomAuth, Telemetry,
};
use crate::virtual_key_auth::tests::support::*;

fn timed_state() -> (Arc<ServerState>, Arc<RecordingTelemetry>, DateTime<Utc>) {
    let moment = Utc
        .with_ymd_and_hms(2026, 6, 1, 12, 0, 0)
        .single()
        .expect("the fixed instant exists");
    let mut state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let telemetry = Arc::new(RecordingTelemetry::default());
    let recorded: Telemetry = Arc::<RecordingTelemetry>::clone(&telemetry);
    let slot = Arc::get_mut(&mut state).expect("the state is unshared");
    slot.virtual_key_auth.clock = Arc::new(FixedClock(moment));
    slot.virtual_key_auth.telemetry = Some(recorded);
    (state, telemetry, moment)
}

#[tokio::test]
async fn receive_span_before_body_then_preflight() {
    let (state, telemetry, moment) = timed_state();
    let master_key = Some(SecretString::from("sk-master"));
    let authenticated = authorized(
        &state,
        master_key,
        request(
            "GET",
            "/v1/models",
            &[("authorization", "Bearer sk-master")],
            "",
        ),
    )
    .await
    .unwrap_or_else(|_| panic!("the master key authenticates"));
    assert_eq!(telemetry.started.load(Ordering::Acquire), 1_usize);
    let stamp = received(&authenticated);
    assert_eq!(stamp.at, Some(moment));
    assert!(matches!(stamp.span, Some(ParentOtelSpan::Opaque)));
}

#[tokio::test]
async fn receive_preserves_timestamp() {
    let (state, telemetry, moment) = timed_state();
    let existing = moment - chrono::Duration::minutes(1);
    let mut request_with_timestamp = request(
        "GET",
        "/v1/models",
        &[("authorization", "Bearer sk-master")],
        "",
    );
    request_with_timestamp.extensions_mut().insert(Received {
        at: Some(existing),
        span: None,
    });
    let authenticated = authorized(
        &state,
        Some(SecretString::from("sk-master")),
        request_with_timestamp,
    )
    .await
    .unwrap_or_else(|_| panic!("an existing receive timestamp is preserved"));
    assert_eq!(received(&authenticated).at, Some(existing));
    assert_eq!(telemetry.started.load(Ordering::Acquire), 1_usize);
}

#[tokio::test]
async fn receive_reuses_parent_span() {
    let (state, telemetry, existing) = timed_state();
    let mut request_with_span = request(
        "GET",
        "/v1/models",
        &[("authorization", "Bearer sk-master")],
        "",
    );
    request_with_span.extensions_mut().insert(Received {
        at: Some(existing),
        span: Some(ParentOtelSpan::Opaque),
    });
    let authenticated = authorized(
        &state,
        Some(SecretString::from("sk-master")),
        request_with_span,
    )
    .await
    .unwrap_or_else(|_| panic!("an existing parent span is reused"));
    assert!(matches!(
        received(&authenticated).span,
        Some(ParentOtelSpan::Opaque)
    ));
    assert_eq!(telemetry.started.load(Ordering::Acquire), 0_usize);
}

#[tokio::test]
async fn preflight_rejects_before_credentials() {
    let denied_state = state_yaml(
        "general_settings:\n  master_key: sk-master\n  allowed_routes:\n    - /v1/embeddings\n",
    );
    let master_key = Some(SecretString::from("sk-master"));
    let denied = authorized(
        &denied_state,
        master_key,
        request(
            "GET",
            "/v1/models",
            &[("authorization", "Bearer sk-master")],
            "",
        ),
    )
    .await
    .expect_err("the route preflight runs before any credential is selected");
    assert_eq!(denied_status(&denied), StatusCode::FORBIDDEN);
    assert!(matches!(
        denied.failure.as_deref(),
        Some(StageFailure::AuthRequestPolicy(_))
    ));
}

#[tokio::test]
async fn safety_before_credentials() {
    let state = state_yaml(
        "general_settings:\n  master_key: sk-master\n  allowed_routes:\n    - /v1/embeddings\n",
    );
    let master_key = Some(SecretString::from("sk-master"));
    let failure = build(
        &state,
        master_key.as_ref(),
        request(
            "POST",
            "/v1/models",
            &[("authorization", "Bearer sk-unknown")],
            "{}",
        ),
    )
    .await
    .expect_err("the pre-db route check rejects the request first");
    assert!(matches!(failure, StageFailure::AuthRequestPolicy(_)));
    let wire = failure_error(&failure).await;
    assert_eq!(wire.error.code, "403");
    assert!(
        wire.error.message.contains("not allowed"),
        "{}",
        wire.error.message
    );
}

#[tokio::test]
async fn named_header_overrides_selection() {
    let state = state_yaml(
        "general_settings:\n  master_key: sk-master\n  litellm_key_header_name: x-custom-key\n",
    );
    let master_key = Some(SecretString::from("sk-master"));
    let resolved = build(
        &state,
        master_key.as_ref(),
        request(
            "GET",
            "/v1/models",
            &[
                ("authorization", "Bearer sk-wrong"),
                ("x-custom-key", "Bearer sk-master"),
            ],
            "",
        ),
    )
    .await
    .expect("the named header selects the master credential");
    let view = token_view(&resolved.token);
    assert_eq!(view.user_role.as_deref(), Some("proxy_admin"));
    assert_eq!(view.api_key.as_deref(), Some("litellm_proxy_master_key"));
}

#[tokio::test]
async fn named_header_wrong_key_defeats_valid_authorization() {
    let state = state_yaml(
        "general_settings:\n  master_key: sk-master\n  litellm_key_header_name: x-custom-key\n",
    );
    let master_key = Some(SecretString::from("sk-master"));
    let failure = build(
        &state,
        master_key.as_ref(),
        request(
            "GET",
            "/v1/models",
            &[
                ("authorization", "Bearer sk-master"),
                ("x-custom-key", "Bearer sk-wrong"),
            ],
            "",
        ),
    )
    .await
    .expect_err("the named header replaces the Authorization credential");
    let wire = failure_error(&failure).await;
    assert_eq!(wire.error.code, "400");
    assert_eq!(wire.error.kind, "no_db_connection");
    assert!(wire.error.param.is_none());
}

#[tokio::test]
async fn mit_custom_structured_string_and_postcheck() {
    let mut state = state_yaml("");
    let answer = Arc::new(CustomAnswer::fields(vec![(
        "user_id",
        JsonData::String("custom-user".to_owned()),
    )]));
    let port: Arc<dyn CustomAuth> = Arc::<CustomAnswer>::clone(&answer);
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .virtual_key_auth
        .custom = Some(port);
    let resolved = build(
        &state,
        None,
        request("GET", "/v1/models", &[("authorization", "Bearer sk-x")], ""),
    )
    .await
    .expect("the structured custom answer authenticates");
    assert_eq!(
        token_view(&resolved.token).user_id.as_deref(),
        Some("custom-user")
    );
    assert!(custom_of(&resolved.token));
    assert_eq!(answer.calls.load(Ordering::Acquire), 1_usize);
}

#[tokio::test]
async fn custom_auth_string_is_rejected() {
    let mut string_state = state_yaml("");
    let string_port: Arc<dyn CustomAuth> =
        Arc::new(CustomAnswer::new(JsonData::String("sk-string".to_owned())));
    Arc::get_mut(&mut string_state)
        .expect("the state is unshared")
        .virtual_key_auth
        .custom = Some(string_port);
    let failure = build(&string_state, None, request("GET", "/v1/models", &[], ""))
        .await
        .expect_err("a string is not a user auth object");
    let wire = failure_error(&failure).await;
    assert_eq!(wire.error.code, "401");
    assert!(
        wire.error
            .message
            .contains("must return a UserAPIKeyAuth object"),
        "{}",
        wire.error.message
    );
}

#[tokio::test]
async fn custom_auth_postcheck_replaces_identity() {
    let mut post_state = state_yaml("litellm_settings:\n  enable_post_custom_auth_checks: true\n");
    let post_check = Arc::new(PostCheck::new(Some("post-user")));
    let post_port: Arc<dyn PostCustomAuth> = Arc::<PostCheck>::clone(&post_check);
    let custom_port: Arc<dyn CustomAuth> = Arc::new(CustomAnswer::fields(vec![(
        "user_id",
        JsonData::String("custom-user".to_owned()),
    )]));
    let slot = Arc::get_mut(&mut post_state).expect("the state is unshared");
    slot.virtual_key_auth.custom = Some(custom_port);
    slot.virtual_key_auth.post = Some(post_port);
    let resolution = build(
        &post_state,
        None,
        request("GET", "/v1/models", &[("authorization", "Bearer sk-x")], ""),
    )
    .await
    .expect("the post check answers");
    assert_eq!(
        token_view(&resolution.token).user_id.as_deref(),
        Some("post-user")
    );
    assert_eq!(post_check.calls.load(Ordering::Acquire), 1_usize);
}

#[tokio::test]
async fn custom_auth_postcheck_requires_hook() {
    let mut missing = state_yaml("litellm_settings:\n  enable_post_custom_auth_checks: true\n");
    let missing_port: Arc<dyn CustomAuth> = Arc::new(CustomAnswer::fields(vec![(
        "user_id",
        JsonData::String("custom-user".to_owned()),
    )]));
    Arc::get_mut(&mut missing)
        .expect("the state is unshared")
        .virtual_key_auth
        .custom = Some(missing_port);
    let failure = build(&missing, None, request("GET", "/v1/models", &[], ""))
        .await
        .expect_err("the configured post check needs an installed hook");
    let wire = failure_error(&failure).await;
    assert!(
        wire.error
            .message
            .contains("no post-check hook is installed"),
        "{}",
        wire.error.message
    );
}

#[tokio::test]
async fn custom_before_public_route() {
    let state = state_yaml("litellm_settings:\n  require_auth_for_metrics_endpoint: false\n");
    let resolved = build(&state, None, request("GET", "/metrics", &[], ""))
        .await
        .expect("the public route answers");
    assert_eq!(
        token_view(&resolved.token).user_role.as_deref(),
        Some("internal_user_viewer")
    );

    let mut custom_state =
        state_yaml("litellm_settings:\n  require_auth_for_metrics_endpoint: false\n");
    let port: Arc<dyn CustomAuth> = Arc::new(CustomAnswer::fields(vec![(
        "user_id",
        JsonData::String("custom-user".to_owned()),
    )]));
    Arc::get_mut(&mut custom_state)
        .expect("the state is unshared")
        .virtual_key_auth
        .custom = Some(port);
    let custom_resolved = build(&custom_state, None, request("GET", "/metrics", &[], ""))
        .await
        .expect("the custom hook answers before the public route");
    assert_eq!(
        token_view(&custom_resolved.token).user_id.as_deref(),
        Some("custom-user")
    );
}

#[tokio::test]
async fn metrics_public_override() {
    let state = state_yaml(
        "general_settings:\n  master_key: sk-master\nlitellm_settings:\n  require_auth_for_metrics_endpoint: false\n",
    );
    let master_key = Some(SecretString::from("sk-master"));
    let resolved = build(
        &state,
        master_key.as_ref(),
        request("GET", "/metrics", &[], ""),
    )
    .await
    .expect("the metrics override makes the route public");
    assert_eq!(
        token_view(&resolved.token).user_role.as_deref(),
        Some("internal_user_viewer")
    );

    let protected = state_yaml("general_settings:\n  master_key: sk-master\n");
    let failure = build(
        &protected,
        master_key.as_ref(),
        request("GET", "/metrics", &[], ""),
    )
    .await
    .expect_err("metrics still requires auth by default");
    let wire = failure_error(&failure).await;
    assert_eq!(wire.error.code, "401");
    assert!(
        wire.error.message.contains("No api key passed in."),
        "{}",
        wire.error.message
    );
}

#[tokio::test]
async fn passthrough_auth_return() {
    let state = state_yaml(
        "general_settings:\n  master_key: sk-master\n  pass_through_endpoints:\n    - path: /v1/rerank\n      auth: false\n",
    );
    let master_key = Some(SecretString::from("sk-master"));
    let resolved = build(
        &state,
        master_key.as_ref(),
        request("POST", "/v1/rerank", &[], ""),
    )
    .await
    .expect("a pass-through endpoint without auth returns an empty identity");
    let view = token_view(&resolved.token);
    assert!(view.api_key.is_none());
    assert!(view.user_role.is_none());

    let failure = build(
        &state,
        master_key.as_ref(),
        request("GET", "/v1/models", &[], ""),
    )
    .await
    .expect_err("a normal route still requires a credential");
    let wire = failure_error(&failure).await;
    assert_eq!(wire.error.code, "401");
}

#[tokio::test]
async fn null_and_empty_credential_error_fields() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let master_key = Some(SecretString::from("sk-master"));
    let failure = build(
        &state,
        master_key.as_ref(),
        request("GET", "/v1/models", &[], ""),
    )
    .await
    .expect_err("a missing credential fails");
    let wire = failure_error(&failure).await;
    assert_eq!(
        wire.error.message,
        "Authentication Error, No api key passed in."
    );
    assert_eq!(wire.error.kind, "auth_error");
    assert_eq!(wire.error.param.as_deref(), Some("None"));
    assert_eq!(wire.error.code, "401");

    let empty_failure = build(
        &state,
        master_key.as_ref(),
        request("GET", "/v1/models", &[("authorization", "Bearer ")], ""),
    )
    .await
    .expect_err("an empty credential fails");
    let empty_wire = failure_error(&empty_failure).await;
    assert_eq!(
        empty_wire.error.message,
        "Authentication Error, Malformed API Key passed in. Ensure Key has `Bearer ` prefix."
    );
    assert_eq!(empty_wire.error.kind, "auth_error");
    assert_eq!(empty_wire.error.param.as_deref(), Some("None"));
    assert_eq!(empty_wire.error.code, "401");
}

#[tokio::test]
async fn user_auth_exact_true_or403() {
    let allowed =
        state_yaml("general_settings:\n  master_key: sk-master\n  allow_user_auth: true\n");
    let master_key = Some(SecretString::from("sk-master"));
    let resolved = build(
        &allowed,
        master_key.as_ref(),
        request(
            "POST",
            "/user/auth",
            &[("authorization", "Bearer sk-any")],
            "",
        ),
    )
    .await
    .expect("allow_user_auth exactly true returns an empty auth object");
    let view = token_view(&resolved.token);
    assert!(view.user_role.is_none());
    assert!(view.api_key.is_none());
}

#[tokio::test]
async fn user_auth_default_is_forbidden() {
    let master_key = Some(SecretString::from("sk-master"));
    let refused = state_yaml("general_settings:\n  master_key: sk-master\n");
    let failure = build(
        &refused,
        master_key.as_ref(),
        request(
            "POST",
            "/user/auth",
            &[("authorization", "Bearer sk-any")],
            "",
        ),
    )
    .await
    .expect_err("without the exact true setting the route is forbidden");
    let wire = failure_error(&failure).await;
    assert_eq!(wire.error.code, "403");
    assert!(
        wire.error
            .message
            .contains("'allow_user_auth' not set or set to False"),
        "{}",
        wire.error.message
    );
}

#[tokio::test]
async fn master_stage_delegation() {
    let mut state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let resolver = Arc::new(FakeResolver::token(token(&[(
        "user_id",
        JsonData::String("user-1".to_owned()),
    )])));
    let port: Arc<dyn MasterKeyResolver> = Arc::<FakeResolver>::clone(&resolver);
    *Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .master_database_auth
        .resolver
        .lock()
        .expect("the resolver slot locks") = Some(port);
    let master_key = Some(SecretString::from("sk-master"));
    let master_outcome = build(
        &state,
        master_key.as_ref(),
        request(
            "GET",
            "/v1/models",
            &[("authorization", "Bearer sk-master")],
            "",
        ),
    )
    .await
    .expect("the master branch answers without the database");
    let view = token_view(&master_outcome.token);
    assert_eq!(view.api_key.as_deref(), Some("litellm_proxy_master_key"));
    assert_eq!(view.user_role.as_deref(), Some("proxy_admin"));
    assert_eq!(view.user_id.as_deref(), Some("default_user_id"));
    assert_eq!(resolver.calls.load(Ordering::Acquire), 0_usize);
}

#[tokio::test]
async fn malformed_body_wins_after_auth_failure() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let denied = authorized(
        &state,
        Some(SecretString::from("sk-master")),
        request(
            "POST",
            "/v1/chat/completions",
            &[
                ("authorization", "Bearer sk-bad"),
                ("content-type", "application/json"),
            ],
            "{",
        ),
    )
    .await
    .expect_err("the invalid key is recorded but the body error answers");
    assert_eq!(denied_status(&denied), StatusCode::BAD_REQUEST);
    assert!(matches!(
        denied.failure.as_deref(),
        Some(StageFailure::ResolvedKey(_))
    ));
}

#[tokio::test]
async fn malformed_body_no_admission_or_reservation() {
    let mut state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let hook = Arc::new(RecordingHook::default());
    let hook_port: Arc<dyn AuthFailureHook> = Arc::<RecordingHook>::clone(&hook);
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .auth_errors
        .hook = Mutex::new(Some(hook_port));
    let gate = Arc::new(Gate::failing(no_db_exception()));
    let rule = admission_rule(Arc::clone(&state), Arc::clone(&gate));
    let mut req = request(
        "POST",
        "/v1/models",
        &[
            ("authorization", "Bearer sk-master"),
            ("content-type", "application/json"),
        ],
        "{",
    );
    req.extensions_mut().insert(Arc::clone(&rule));
    let denied = authorized(&state, Some(SecretString::from("sk-master")), req)
        .await
        .expect_err("the malformed body answers before admission");
    assert_eq!(denied_status(&denied), StatusCode::BAD_REQUEST);
    assert_eq!(gate.runs.load(Ordering::Acquire), 0_usize);
    let seen = hook.seen.lock().expect("the hook log locks");
    assert_eq!(seen.len(), 1_usize);
    assert_eq!(seen[0].user_id.as_deref(), Some("default_user_id"));
    assert!(!seen[0].has_reservation);
    drop(seen);
}

#[tokio::test]
async fn recovered_admission_early_return() {
    let state = state_yaml(
        "general_settings:\n  master_key: secret-master-key\n  allow_requests_on_db_unavailable: true\n",
    );
    let gate = Arc::new(Gate::failing(no_db_exception()));
    let rule = admission_rule(Arc::clone(&state), Arc::clone(&gate));
    let mut req = request(
        "GET",
        "/v1/models",
        &[("authorization", "Bearer secret-master-key")],
        "",
    );
    req.extensions_mut().insert(Arc::clone(&rule));
    let authenticated = authorized(&state, Some(SecretString::from("secret-master-key")), req)
        .await
        .unwrap_or_else(|_| panic!("the outage recovery lets the request through"));
    assert!(rule.recovered.load(Ordering::Acquire));
    assert_eq!(gate.runs.load(Ordering::Acquire), 1_usize);
    let applied = rule
        .applied
        .lock()
        .expect("the applied token locks")
        .clone()
        .expect("the recovery stored its identity");
    assert_eq!(
        token_view(&extension(&authenticated)).user_id,
        token_view(&applied).user_id
    );
    assert!(principal_subject(&authenticated).is_some());
}

#[tokio::test]
async fn scopes_close_before_identity_baggage() {
    let mut state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let order = Arc::new(Mutex::new(Vec::new()));
    let scopes: Arc<dyn AuthScopes> = Arc::new(RecordingScopes {
        order: Arc::clone(&order),
    });
    let seal: Arc<dyn IdentitySeal> = Arc::new(RecordingSeal {
        order: Arc::clone(&order),
    });
    let slot = Arc::get_mut(&mut state).expect("the state is unshared");
    slot.virtual_key_auth.scopes = scopes;
    slot.virtual_key_auth.identity_seal = seal;
    let master_key = Some(SecretString::from("sk-master"));
    authorized(
        &state,
        master_key,
        request(
            "GET",
            "/v1/models",
            &[("authorization", "Bearer sk-master")],
            "",
        ),
    )
    .await
    .unwrap_or_else(|_| panic!("the master request passes the scopes"));
    assert_eq!(
        *order.lock().expect("the order log locks"),
        vec!["enter", "close", "seal"]
    );
}

#[tokio::test]
async fn deferred_body_failure_logging() {
    let mut state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let hook = Arc::new(RecordingHook::default());
    let hook_port: Arc<dyn AuthFailureHook> = Arc::<RecordingHook>::clone(&hook);
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .auth_errors
        .hook = Mutex::new(Some(hook_port));
    let denied = authorized(
        &state,
        Some(SecretString::from("sk-master")),
        request(
            "POST",
            "/v1/models",
            &[
                ("authorization", "Bearer sk-master"),
                ("content-type", "application/json"),
            ],
            "{",
        ),
    )
    .await
    .expect_err("the deferred body error answers after identity is resolved");
    assert_eq!(denied_status(&denied), StatusCode::BAD_REQUEST);
    let seen = hook.seen.lock().expect("the hook log locks");
    assert_eq!(seen.len(), 1_usize);
    assert_eq!(seen[0].user_id.as_deref(), Some("default_user_id"));
    assert!(
        seen[0].error_type.contains("BadRequest"),
        "{}",
        seen[0].error_type
    );
    drop(seen);
}

#[test]
fn body_source_preserves_path_parameters() {
    let state = state_yaml("");
    let request = request("POST", "/v1/models", &[], "");
    let (parts, _) = request.into_parts();
    let bytes = Bytes::new();
    let source = Source {
        parts: &parts,
        bytes: &bytes,
        state: &state,
    };
    let body: JsonObject =
        serde_json::from_str(r#"{"model":"gpt-test"}"#).expect("the source body is valid JSON");
    assert_eq!(source.populate_path_params(body.clone()).unwrap(), body);
}

// a text route refuses an oversized collection before the reader meets the broken tail it decodes; chat reads on
#[rstest]
#[case::text_at_limit("/v1/completions", 256, false)]
#[case::text_over("/v1/completions", 257, true)]
#[case::bare_over("/completions", 257, true)]
#[case::engine_over("/engines/m/completions", 257, true)]
#[case::engine_named_chat("/engines/chat/completions", 257, true)]
#[case::deployment_named_chat("/openai/deployments/chat/completions", 257, true)]
#[case::chat_over("/v1/chat/completions", 257, false)]
#[case::chat_engine_over("/engines/m/chat/completions", 257, false)]
#[tokio::test]
async fn text_collections_counted_before_the_body(
    #[case] path: &str,
    #[case] count: usize,
    #[case] refused: bool,
) {
    let state = state_yaml("");
    let names = vec![r#""x""#; count].join(",");
    let text = format!(r#"{{"model":"m","prompt":"hi","allowed_openai_params":[{names}],"#);
    let incoming = request("POST", path, &[("content-type", "application/json")], &text);
    let (parts, _) = incoming.into_parts();
    let bytes = Bytes::from(text);
    let mut source = Source {
        parts: &parts,
        bytes: &bytes,
        state: &state,
    };
    let Err(BodyReadError::Proxy(exception)) = source.read_body().await else {
        panic!("{path} read a broken body");
    };
    let counted = exception.message == "allowed_openai_params exceeds 256 entries or 64 KiB";
    assert_eq!(
        counted, refused,
        "{path} with {count} names: {}",
        exception.message
    );
    if refused {
        let fields = (exception.code.as_str(), exception.param.as_deref());
        assert_eq!(fields, ("400", None));
        assert_eq!(exception.error_type, "invalid_request_error");
    }
}

// a stage failure hands its hooks the decoded body, unless the reader deferred a parse failure and kept an empty one
#[rstest]
#[case::readable(None, 3)]
#[case::deferred(Some(no_db_exception()), 0)]
#[tokio::test]
async fn overflow_keeps_the_failure_body_unread(
    #[case] parse_failure: Option<ProxyException>,
    #[case] fields: usize,
) {
    let mut state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let hook = Arc::new(RecordingHook::default());
    let hook_port: Arc<dyn AuthFailureHook> = Arc::<RecordingHook>::clone(&hook);
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .auth_errors
        .hook = Mutex::new(Some(hook_port));
    let text = r#"{"model":"m","prompt":"hi","allowed_openai_params":["x"]}"#;
    let headers = [("content-type", "application/json")];
    let mut incoming = request("POST", "/v1/completions", &headers, text);
    incoming.extensions_mut().insert(Arc::clone(&state));
    let (parts, _) = incoming.into_parts();
    let parsed = DeferredBody {
        body: JsonObject::new(),
        parse_failure,
    };
    let failure = StageFailure::AuthRequestPolicy(Box::new(no_db_exception()));
    let bytes = Bytes::from(text);
    let denied = deny(parts, &bytes, parsed, failure, stage_failure_response).await;
    assert!(denied.failure.is_some());
    let seen = hook.seen.lock().expect("the hook log locks");
    let counted: Vec<usize> = seen.iter().map(|identity| identity.body_fields).collect();
    drop(seen);
    assert_eq!(counted, vec![fields]);
}

// the trace body stays unread for the auth path, so only the method and route reach the decision
#[tokio::test]
async fn otlp_trace_body_is_not_read() {
    let state = state_yaml("");
    let request = request(
        "POST",
        "/v1/traces",
        &[("content-type", "application/json")],
        "",
    );
    let (parts, _) = request.into_parts();
    let bytes = Bytes::from_static(br#"{"model":"otlp"}"#);
    let mut source = Source {
        parts: &parts,
        bytes: &bytes,
        state: &state,
    };
    let body = source
        .read_body()
        .await
        .expect("the trace body is skipped by the auth read");
    assert!(body.is_empty());
}

#[tokio::test]
async fn agent_header_casefold_first_trim_and_nonagent_ignore() {
    let headers = header_map(&[("X-LiteLLM-User-Id", " u1 "), ("x-litellm-team-id", " t1 ")]);
    let mut agent = token(&[("agent_id", JsonData::String("agent-1".to_owned()))]);
    lifecycle::prepare(&mut agent, &headers);
    let caller = caller_of(&agent).expect("an agent key reads the caller headers");
    assert_eq!(caller.user_id.as_deref(), Some("u1"));
    assert_eq!(caller.team_id.as_deref(), Some("t1"));

    let mut first = header_map(&[("x-litellm-user-id", "first")]);
    first.append("x-litellm-user-id", HeaderValue::from_static("second"));
    let mut first_agent = token(&[("agent_id", JsonData::String("agent-1".to_owned()))]);
    lifecycle::prepare(&mut first_agent, &first);
    assert_eq!(
        caller_of(&first_agent)
            .expect("the first header value wins")
            .user_id
            .as_deref(),
        Some("first")
    );

    let empty = header_map(&[("x-litellm-user-id", ""), ("x-litellm-team-id", "")]);
    let mut empty_agent = token(&[("agent_id", JsonData::String("agent-1".to_owned()))]);
    lifecycle::prepare(&mut empty_agent, &empty);
    assert!(caller_of(&empty_agent).is_none());

    let mut plain = token(&[("user_id", JsonData::String("user-1".to_owned()))]);
    lifecycle::prepare(&mut plain, &headers);
    assert!(caller_of(&plain).is_none());
}

#[tokio::test]
async fn concurrent_request_isolation() {
    let mut state = state_yaml("");
    let echo: Arc<dyn CustomAuth> = Arc::new(CustomEcho { agent: None });
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .virtual_key_auth
        .custom = Some(echo);
    let first = request(
        "GET",
        "/v1/models",
        &[("authorization", "Bearer sk-first")],
        "",
    );
    let second = request(
        "GET",
        "/v1/models",
        &[("authorization", "Bearer sk-second")],
        "",
    );
    let (first_result, second_result) = tokio::join!(
        authorized(&state, None, first),
        authorized(&state, None, second)
    );
    let first_auth = first_result.unwrap_or_else(|_| panic!("the first request authenticates"));
    let second_auth = second_result.unwrap_or_else(|_| panic!("the second request authenticates"));
    assert_eq!(principal_subject(&first_auth).as_deref(), Some("sk-first"));
    assert_eq!(
        principal_subject(&second_auth).as_deref(),
        Some("sk-second")
    );
    assert_eq!(
        token_view(&extension(&first_auth)).user_id.as_deref(),
        Some("sk-first")
    );
    assert_eq!(
        token_view(&extension(&second_auth)).user_id.as_deref(),
        Some("sk-second")
    );
}

async fn downstream(Extension(called): Extension<Arc<AtomicBool>>) -> &'static str {
    called.store(true, Ordering::Release);
    "reached"
}

fn application(state: Arc<ServerState>, called: Arc<AtomicBool>) -> Router {
    routes::tests::router(
        state,
        Router::new().route("/v1/chat/completions", post(downstream)),
        Router::new(),
    )
    .layer(Extension(called))
}

#[tokio::test]
async fn unauthorized_never_dispatches() {
    let called = Arc::new(AtomicBool::new(false));
    let application = application(
        state_yaml("general_settings:\n  master_key: sk-master\n"),
        Arc::clone(&called),
    );
    let response = application
        .oneshot(
            Request::post("/v1/chat/completions")
                .body(Body::empty())
                .expect("the request builds"),
        )
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(!called.load(Ordering::Acquire));
}

#[tokio::test]
async fn revoked_key_no_dispatch() {
    let mut state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let resolver = Arc::new(FakeResolver::invalid());
    let port: Arc<dyn MasterKeyResolver> = Arc::<FakeResolver>::clone(&resolver);
    let slot = Arc::get_mut(&mut state).expect("the state is unshared");
    slot.auth_key_validation.has_database = true;
    *slot
        .master_database_auth
        .resolver
        .lock()
        .expect("the resolver slot locks") = Some(port);
    let called = Arc::new(AtomicBool::new(false));
    let response = application(state, Arc::clone(&called))
        .oneshot(
            Request::post("/v1/chat/completions")
                .header("authorization", "Bearer sk-revoked")
                .body(Body::empty())
                .expect("the request builds"),
        )
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the error body is readable");
    let text = String::from_utf8(bytes.to_vec()).expect("the error body is UTF-8");
    assert!(text.contains("invalid virtual key"), "{text}");
    assert!(!called.load(Ordering::Acquire));
    assert_eq!(resolver.calls.load(Ordering::Acquire), 1_usize);
}

async fn echo_caller(Extension(context): Extension<AuthContext>) -> String {
    context.principal.subject
}

#[tokio::test]
async fn pre_authenticated_request_keeps_its_caller() {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"pre-authenticated","auth_method":"api_key"}"#,
    )
    .expect("the pre-authenticated principal");
    let application = routes::tests::router(
        state,
        Router::new().route("/v1/chat/completions", get(echo_caller)),
        Router::new(),
    );
    let mut request = Request::get("/v1/chat/completions")
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(AuthContext { principal });
    let response = application
        .oneshot(request)
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body is readable");
    assert_eq!(
        String::from_utf8(bytes.to_vec()).expect("the body is UTF-8"),
        "pre-authenticated"
    );
}

#[test]
fn stage_failure_debug_identifies_variant() {
    let text = format!("{:?}", StageFailure::Unhandled);
    assert!(text.contains("StageFailure"));
    assert!(text.contains("kind"));
}
