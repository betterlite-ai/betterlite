use super::{
    Json, JsonObject, Ordering, ServerState,
    accounting::{KEY, MEMBER},
};
use crate::{
    auth::auth_admission::{
        install::{AdmissionFacts, install_rule},
        rule::AuthAdmissionRule,
    },
    auth_context::testing::caller_through_key_stage,
    proxy_router::tests::router_over,
    routes::auto_router_preview::{PATH, routes},
    routing::strategy_registration::install_with_classifier,
};
use crate::{
    routes::tests::{CatalogDatabase, empty_config, state_for},
    routing::automatic_router_pipeline::complexity::preview::declared,
};
use async_trait::async_trait;
use axum::{
    body::{Body, Bytes, to_bytes},
    http::Request,
};
use betterlite_auth::{
    auth_admission::input::{CentralChecksGate, CommonChecksRun},
    auth_limit_inputs::account::account_limits,
    central_auth_checks::error::CentralChecksError,
};
use betterlite_router::llm_classifier::call::{
    ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply,
};
use betterlite_router::strategy_registration::complexity::gateway::TypesafeSecrets;
use betterlite_router::{
    complexity_adaptive_placement::facts::ModelDeclaration,
    deployment_identity::spec::DeploymentSpec,
};
use betterlite_server_inference::router_preview_validation::MAX_BYTES;
use secrecy::SecretString;
use std::sync::{Arc, atomic::AtomicUsize};
use tower::ServiceExt as _;

pub(super) const ADMIN: &str =
    r#"{"user_id":"owner","user_role":"proxy_admin","api_key":"hashed-key"}"#;
pub(super) const LLM: &str = r#""classifier_type":"llm","classifier_llm_config":{"model":"judge"}"#;

pub(super) const LOCAL: &str = r#""classifier_type":"heuristic""#;
pub(super) const LIMITED: &str = r#"{"user_role":"proxy_admin","models":["large"]}"#;
const MODELS: &str = r#"[{"model_name":"outside","litellm_params":{"model":"openai/gpt-4o"}},{"model_name":"fast","litellm_params":{"model":"openai/gpt-4o-mini","input_cost_per_token":0.000001}},{"model_name":"small","litellm_params":{"model":"openai/gpt-4o-mini"}},{"model_name":"large","litellm_params":{"model":"openai/gpt-4o"}},{"model_name":"judge","litellm_params":{"model":"openai/gpt-4o-mini"}}]"#;

pub(super) struct Judge {
    pub(super) calls: AtomicUsize,
    pub(super) fail: bool,
}
#[async_trait]
impl ClassifierCompletion for Judge {
    async fn complete(
        &self,
        call: &ClassifierCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        assert_eq!(call.model, "judge");
        let owner = Json::Text("owner".to_owned());
        assert_eq!(call.metadata.get("user_api_key_user_id"), Some(&owner));
        let hash = Json::Text("hashed-key".to_owned());
        assert_eq!(call.metadata.get("user_api_key_hash"), Some(&hash));
        if self.fail {
            return Err(ClassifierCallError::Timeout);
        }
        Ok(ClassifierReply {
            content: r#"{"tier":"COMPLEX"}"#.to_owned(),
            cost: None,
        })
    }
}

pub(super) async fn register(state: &Arc<ServerState>, fail: bool) -> Arc<Judge> {
    let rows = serde_json::from_str(MODELS).unwrap();
    let router = router_over(&state.config, rows);
    assert!(state.shared.router.install(router));
    let judge = Arc::new(Judge {
        calls: AtomicUsize::new(0),
        fail,
    });
    let install = install_with_classifier(state, Some(Arc::<Judge>::clone(&judge)));
    install.await.unwrap();
    judge
}

struct Observe {
    inner: Arc<dyn CentralChecksGate>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl CentralChecksGate for Observe {
    async fn run(&self, request: CommonChecksRun<'_>) -> Result<(), CentralChecksError> {
        let limits = account_limits(request.token);
        assert_eq!(limits.team_id, Some("t"));
        assert_eq!(limits.hashed_api_key, Some(KEY));
        let result = self.inner.run(request).await;
        self.calls.fetch_add(1, Ordering::Relaxed);
        result
    }
}

pub(super) async fn send(state: &Arc<ServerState>, actor: &str, config: &str) -> (u16, JsonObject) {
    let body = format!(
        r#"{{"messages":[{{"role":"other","content":[{{}}],"tool_call_id":15}},{{"role":"user","content":[{{}},{{"type":"text","text":"what is 2+2"}}]}}],"complexity_router_config":{config}}}"#
    );
    post_body(state, actor, body).await
}

pub(super) async fn post_body(
    state: &Arc<ServerState>,
    actor: &str,
    body: String,
) -> (u16, JsonObject) {
    let context = caller_through_key_stage(actor);
    let bytes = Bytes::from(body);
    let post = Request::post(PATH)
        .extension(context.clone())
        .extension(Arc::clone(state));
    let mut request = post.body(Body::from(bytes.clone())).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    if actor == MEMBER {
        let facts = AdmissionFacts {
            token: context.principal.source_key.0.as_ref().unwrap(),
            context: &context,
            bytes: &bytes,
            master: Some(state.config.general_settings.master_key.as_ref().unwrap()),
            force_virtual_key_checks: false,
            stage_loop: false,
            api_key: SecretString::from("sk-member"),
            cli_model: None,
        };
        install_rule(&mut request, facts).await.unwrap();
        let installed = request
            .extensions_mut()
            .get_mut::<Arc<AuthAdmissionRule>>()
            .unwrap();
        let rule = Arc::get_mut(installed).unwrap();
        rule.checks = Arc::new(Observe {
            inner: Arc::clone(&rule.checks),
            calls: Arc::clone(&calls),
        });
    }
    let response = routes(state).oneshot(request).await.unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), usize::from(actor == MEMBER));
    let status = response.status().as_u16();
    let data = to_bytes(response.into_body(), MAX_BYTES).await.unwrap();
    (status, serde_json::from_slice(&data).unwrap())
}

pub(super) async fn adaptive() -> (ModelDeclaration, JsonObject, JsonObject) {
    let state = state_for(&empty_config());
    let _judge = register(&state, false).await;
    let live = state.shared.strategies.get().unwrap();
    let router = state.shared.router.get().unwrap();
    let mut catalog = (*router.catalog_snapshot()).clone();
    let updated = DeploymentSpec {
        model_name: "live-candidate".to_owned(),
        model_info: serde_json::from_str(r#"{"db_model":true,"adaptive_router_preferences":{"quality_tier":2,"strengths":["general"]}}"#).unwrap(),
        litellm_params: serde_json::from_str(r#"{"model":"openai/gpt-4o-mini","input_cost_per_token":0.000002}"#).unwrap(),
        extra: JsonObject::new(),
    };
    catalog.push(updated);
    let mut marker = DeploymentSpec {
        model_name: "draft".to_owned(),
        model_info: JsonObject::new(),
        litellm_params: serde_json::from_str(r#"{"model":"auto_router/complexity_router","complexity_router_config":{"adaptive":true,"tiers":{"MEDIUM":"live-candidate","COMPLEX":"fast"}}}"#).unwrap(),
        extra: JsonObject::new(),
    };
    let secrets = TypesafeSecrets::default();
    let mut facts = declared(&catalog, live, &mut marker, None, secrets)
        .unwrap()
        .facts
        .models;
    *router.catalog.write().unwrap() = Arc::new(catalog);
    let body = r#"{"prompt":"hello","complexity_router_config":{"adaptive":true,"adaptive_weights":{"quality":0,"cost":1},"tier_distance_penalty":0,"adaptive_eligible":"all","tiers":{"MEDIUM":"live-candidate","COMPLEX":"fast"}}}"#;
    let (status, result) = post_body(&state, ADMIN, body.to_owned()).await;
    assert_eq!(status, 200, "{result:?}");
    let mut changed = (*router.catalog_snapshot()).clone();
    let candidate = changed.models.last_mut().unwrap();
    candidate
        .litellm_params
        .shift_remove("input_cost_per_token")
        .unwrap();
    *router.catalog.write().unwrap() = Arc::new(changed);
    let (new_status, repriced) = post_body(&state, ADMIN, body.to_owned()).await;
    assert_eq!(new_status, 200, "{repriced:?}");
    (facts.pop().unwrap(), result, repriced)
}

pub(super) async fn cross_team() -> (u16, JsonObject) {
    let db = CatalogDatabase::open(4).await;
    db.execute(
        r#"INSERT INTO "LiteLLM_TeamTable" (team_id, models) VALUES ('requested', ARRAY['large']);
           INSERT INTO "LiteLLM_AccessGroupTable"
               (access_group_id, access_group_name, access_model_names, assigned_team_ids)
           VALUES ('group', 'Readers', ARRAY['small'], ARRAY['original'])"#,
    )
    .await;
    let state = db.state(&empty_config());
    let _judge = register(&state, false).await;
    let actor = r#"{"user_role":"proxy_admin","team_id":"original","access_group_ids":["group"],"models":["large"]}"#;
    let config = r#"{"tiers":{"SIMPLE":"small","MEDIUM":"small"}},"team_id":"requested""#;
    let result = send(&state, actor, config).await;
    drop(state);
    db.close().await;
    result
}

pub(super) async fn restricted() -> (JsonObject, JsonObject) {
    let db = CatalogDatabase::open(4).await;
    db.execute(r#"INSERT INTO "LiteLLM_TeamTable" (team_id, models) VALUES ('requested', ARRAY['small','large','judge'])"#).await;
    let state = db.state(&empty_config());
    let _judge = register(&state, false).await;
    let config = r#"{"tiers":{"SIMPLE":"outside"},"keyword_tier_rules":[{"keywords":["2+2"],"tier":"SIMPLE"}]}"#;
    let (status, global) = send(&state, ADMIN, config).await;
    assert_eq!(status, 200);
    let scoped = format!(r#"{config},"team_id":"requested""#);
    let (team_status, team) = send(&state, ADMIN, &scoped).await;
    assert_eq!(team_status, 200);
    drop(state);
    db.close().await;
    (global, team)
}
