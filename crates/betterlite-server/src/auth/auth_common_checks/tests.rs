#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_common_checks::context::{RequestMetadataPort as _, TraceIdPort as _};
use betterlite_auth::auth_common_checks::error::CommonChecksError;
use betterlite_auth::auth_prefetch::rows::CachedProject;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::auth_common_checks::Settings as CommonSettings;
use betterlite_config::sections::auth_pricing::{MaxBudget, Settings as PricingSettings};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::ports::{CoreMetadata, HeaderTrace};
use super::prefetch;
use super::rule::CommonChecksRule;
use super::stage_input;
use crate::auth::auth_identity::{
    AuthBackend, AuthContext, INSTALLED_STAGES, StageFailure, StageInput, dispatch,
};
use crate::auth::auth_tenant_budgets::TenantBudgetRule;
use crate::auth::model_grant_intersection::GrantRule;
use crate::auth::prefetch_stage;
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::ServerState;

// a recognized route, so the auth chain runs before the marking handler
const MODEL_ROUTE: &str = "/v1/files";
const CHAT_ROUTE: &str = "/v1/chat/completions";
const MASTER_KEY: &str = "secret-master-key";
const PLAIN_KEY: &str = r#"{"token":"sk-plain"}"#;
const BLOCKED_TEAM: &str = r#"{"team_id":"team-1","blocked":true}"#;

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the test config loads")
}

fn master_context(master_key: &SecretString) -> AuthContext {
    let input = StageInput::MasterKey(Some(master_key.clone()));
    let Ok(context) = dispatch(AuthBackend::MasterKey, &input, master_key) else {
        panic!("the master key stage authenticates");
    };
    context
}

fn key() -> UserAPIKeyAuth {
    let JsonData::Object(fields) =
        serde_json::from_str(PLAIN_KEY).expect("the key fixture decodes")
    else {
        panic!("the key fixture is an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key fixture constructs")
}

// every field named, since the injected rule starts empty apart from the rows a case sets
fn rule(auth: Option<UserAPIKeyAuth>, team: Option<LiteLLMTeamTable>) -> Arc<CommonChecksRule> {
    Arc::new(CommonChecksRule {
        auth,
        team,
        team_cached: None,
        project: None,
        user: None,
        end_user: None,
        global_spend: None,
        skip_budget_checks: false,
        catalog: None,
        view: None,
        provider: None,
        global_model_aliases: BTreeMap::new(),
        team_lookup: None,
        teams: Arc::new(TeamBudgetRule::default()),
        tenant: Arc::new(TenantBudgetRule::default()),
        grant: Arc::new(GrantRule::default()),
        agent_access: None,
        user_alerts: None,
        end_user_budget: None,
        team_org: None,
        resources: None,
        registry: Arc::new(AgentRegistry::default()),
        reservation_counters: None,
    })
}

#[tokio::test]
async fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::AuthCommonChecks));

    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let config = config();
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .body(Body::empty())
        .expect("the request builds");
    let injected = rule(Some(key()), None);
    request.extensions_mut().insert(Arc::clone(&injected));
    request.extensions_mut().insert(state_for(&config));
    let body = Bytes::from_static(br#"{"model":"gpt-4"}"#);
    let Ok(staged) = stage_input(&request, Some(&context), Some(&body)) else {
        panic!("the B732 constructor builds the stage input");
    };
    let Ok(StageInput::AuthCommonChecks(stage)) = prefetch_stage(staged).await else {
        panic!("the installed common checks stage forwards the request");
    };
    let Ok(forwarded) = dispatch(
        AuthBackend::AuthCommonChecks,
        &StageInput::AuthCommonChecks(stage),
        &master_key,
    ) else {
        panic!("the B732 constructor dispatches to the production common checks stage");
    };
    assert_eq!(forwarded.principal.subject, "master_key");
    assert!(
        injected
            .tenant
            .applied
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some(),
        "the stage keeps the token its checks applied"
    );
}

#[test]
fn debug_lists_the_rule_fields() {
    let rendered = format!("{:?}", rule(Some(key()), None));
    assert!(rendered.contains("has_auth"), "{rendered}");
    assert!(rendered.contains("skip_budget_checks"), "{rendered}");
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

fn application(config: &Config, rule: Arc<CommonChecksRule>) -> Router {
    routes::tests::router(
        state_for(config),
        Router::new().route(MODEL_ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(rule))
}

fn request_to(reached: &Arc<AtomicBool>) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(MODEL_ROUTE)
        .header(header::AUTHORIZATION, "Bearer secret-master-key")
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(reached));
    request
}

#[tokio::test]
async fn failure_stops_downstream() {
    let reached = Arc::new(AtomicBool::new(false));
    let team = serde_json::from_str(BLOCKED_TEAM).expect("the blocked team decodes");
    let response = application(&config(), rule(None, Some(team)))
        .oneshot(request_to(&reached))
        .await
        .expect("the request reaches the router");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{text}");
    assert!(
        text.contains("Team=team-1 is blocked. Update via `/team/unblock` if you're an admin."),
        "{text}"
    );
    assert!(text.contains("\"type\":\"auth_error\""), "{text}");
    assert!(text.contains("\"code\":\"401\""), "{text}");
    assert!(!reached.load(Ordering::Acquire));
}

const CONFIGURED: &str = "general_settings:\n  master_key: secret-master-key\n  apply_user_budget_to_team_keys: true\n  enforce_user_param: true\n  reject_clientside_metadata_tags: true\nlitellm_settings:\n  block_requests_for_models_without_pricing: true\n  max_budget: 10.0\n";

fn configured() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIGURED)
    .expect("the configured test config loads")
}

#[test]
fn stage_input_reads_the_state_and_settings() {
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let config = configured();
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(state_for(&config));
    let Ok(StageInput::AuthCommonChecks(stage)) = stage_input(&request, Some(&context), None)
    else {
        panic!("the B732 constructor builds the stage input");
    };
    assert_eq!(
        stage.settings,
        CommonSettings {
            block_unpriced: true,
            apply_user_budget_to_team_keys: true,
        }
    );
    assert_eq!(
        stage.pricing_settings,
        PricingSettings {
            enforce_user_param: true,
            reject_clientside_tags: true,
            max_budget: MaxBudget::Finite(Decimal::TEN),
        }
    );
    assert!(!stage.database);
    assert!(stage.tools.is_some());
}

#[test]
fn stage_input_reads_the_body_headers_and_query() {
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let request = Request::builder()
        .method("POST")
        .uri(format!("{CHAT_ROUTE}?user_id=user-1&other=2"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-litellm-trace-id", "trace-1")
        .body(Body::empty())
        .expect("the request builds");
    let body = Bytes::from_static(br#"{"model":"gpt-4"}"#);
    let Ok(StageInput::AuthCommonChecks(stage)) =
        stage_input(&request, Some(&context), Some(&body))
    else {
        panic!("the B732 constructor builds the stage input");
    };
    assert_eq!(stage.user_id_query.as_deref(), Some("user-1"));
    assert_eq!(
        stage.body.get("model"),
        Some(&Json::Text("gpt-4".to_owned()))
    );
    assert_eq!(
        stage
            .trace_headers
            .get("x-litellm-trace-id")
            .map(String::as_str),
        Some("trace-1")
    );
}

#[test]
fn metadata_port_preserves_the_body_and_seeds_the_slot() {
    let mut body = JsonObject::new();
    body.insert("model".to_owned(), Json::Text("gpt-4".to_owned()));
    CoreMetadata.pre_seed_metadata(&mut body, "/v1/messages");
    assert_eq!(
        body.get("litellm_metadata"),
        Some(&Json::Object(IndexMap::new()))
    );
    assert_eq!(body.get("model"), Some(&Json::Text("gpt-4".to_owned())));
}

#[test]
fn metadata_port_merges_the_key_tags() {
    let mut body = JsonObject::new();
    body.insert("model".to_owned(), Json::Text("gpt-4".to_owned()));
    let key_metadata = Payload(BTreeMap::from([(
        "tags".to_owned(),
        JsonData::Array(vec![JsonData::String("key-tag".to_owned())]),
    )]));
    CoreMetadata.apply_key_tags(&mut body, &key_metadata);
    let Some(Json::Object(metadata)) = body.get("metadata") else {
        panic!("the key tags land in metadata");
    };
    assert_eq!(
        metadata.get("tags"),
        Some(&Json::List(vec![Json::Text("key-tag".to_owned())]))
    );
    assert_eq!(body.get("model"), Some(&Json::Text("gpt-4".to_owned())));
}

#[test]
fn metadata_port_reads_the_request_tags() {
    let mut body = JsonObject::new();
    let mut metadata = IndexMap::new();
    metadata.insert(
        "tags".to_owned(),
        Json::List(vec![Json::Text("client".to_owned())]),
    );
    body.insert("metadata".to_owned(), Json::Object(metadata));
    assert_eq!(CoreMetadata.tags(&body), vec!["client".to_owned()]);
}

#[test]
fn header_trace_reads_the_explicit_trace_header() {
    let mut headers = IndexMap::new();
    headers.insert("x-litellm-trace-id".to_owned(), "trace-1".to_owned());
    assert_eq!(HeaderTrace.chain_id(&headers), Some("trace-1".to_owned()));
    assert_eq!(HeaderTrace.chain_id(&IndexMap::new()), None);
}

const BUDGETED_PROJECT: &str =
    r#"{"project_id":"project-1","litellm_budget_table":{"budget_id":"b1","max_budget":5.0}}"#;

fn budgeted_project() -> CachedProject {
    CachedProject {
        project: serde_json::from_str::<ProjectTable>(BUDGETED_PROJECT)
            .expect("the project fixture decodes"),
        last_refreshed_at: None,
    }
}

#[tokio::test]
async fn unverifiable_project_spend_stops_the_stage() {
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let config = config();
    let mut injected = rule(Some(key()), None);
    Arc::get_mut(&mut injected)
        .expect("the rule is not shared yet")
        .project = Some(budgeted_project());
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(&injected));
    request.extensions_mut().insert(state_for(&config));
    let body = Bytes::from_static(br#"{"model":"gpt-4"}"#);
    let Ok(StageInput::AuthCommonChecks(mut stage)) =
        stage_input(&request, Some(&context), Some(&body))
    else {
        panic!("the B732 constructor builds the stage input");
    };
    let error = prefetch(&mut stage)
        .await
        .expect_err("a rule without a reader cannot verify the project spend");
    let CommonChecksError::Spend(failure) = &error else {
        panic!("the project read fails as a spend failure");
    };
    assert!(
        failure.to_string().contains("could not be verified"),
        "{failure}"
    );
    let StageFailure::AuthCommonChecks(exception) = super::wiring::stage_failure(error) else {
        panic!("the spend failure is a common checks failure");
    };
    assert_eq!(exception.code, "503");
}

fn common_settings(state: &Arc<ServerState>, context: &AuthContext) -> CommonSettings {
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(state));
    let Ok(StageInput::AuthCommonChecks(checks)) = stage_input(&request, Some(context), None)
    else {
        panic!("the B732 constructor builds the stage input");
    };
    checks.settings
}

// common_checks reads the module attribute per request, so a stored flag decides the next unpriced model
#[test]
fn db_override_block_requests_for_models_without_pricing() {
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let context = master_context(&master_key);
    let state = state_for(&configured());
    assert!(common_settings(&state, &context).block_unpriced);
    state.shared.config_sync.runtime_overrides.set(
        "block_requests_for_models_without_pricing",
        JsonValue::Bool(false),
    );
    let stored = common_settings(&state, &context);
    assert!(!stored.block_unpriced);
    assert!(stored.apply_user_budget_to_team_keys);
}
