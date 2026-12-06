#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::model_info_v1::pipeline::Effects as _;
use rstest::rstest;
use serde_json::Number;
use tower::ServiceExt as _;

use super::routes;
use super::world::World;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const CONFIG: &str = "
model_list:
  - model_name: first
    litellm_params: {model: openai/gpt-4o, api_key: sk-first, timeout: 30, ssl_verify: false, litellm_credential_name: cred-a}
    model_info: {id: id-first, access_groups: [group-a]}
  - model_name: second
    litellm_params: {model: openai/gpt-4o-mini, api_key: sk-second}
    model_info: {id: id-second}
router_settings:
  model_group_alias:
    alias-first: first
    hidden-alias: {model: first, hidden: true}
";

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn deployment(name: &str, params: &[(&str, &str)], info: &[(&str, &str)]) -> JsonObject {
    let payload = params
        .iter()
        .map(|(key, value)| ((*key).to_owned(), text(value)))
        .collect();
    let metadata = info
        .iter()
        .map(|(key, value)| ((*key).to_owned(), text(value)))
        .collect();
    [
        ("model_name".to_owned(), text(name)),
        ("litellm_params".to_owned(), Json::Object(payload)),
        ("model_info".to_owned(), Json::Object(metadata)),
    ]
    .into_iter()
    .collect()
}

fn state_of(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .expect("config");
    state_for(&config)
}

fn name_of(row: &Json) -> String {
    match row {
        Json::Object(fields) => match fields.get("model_name") {
            Some(Json::Text(name)) => name.clone(),
            None
            | Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            ) => String::new(),
        },
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            String::new()
        }
    }
}

fn listed_names(body: &Json) -> Vec<String> {
    let Json::Object(fields) = body else {
        panic!("object body");
    };
    let Some(Json::List(rows)) = fields.get("data") else {
        panic!("data list");
    };
    rows.iter().map(name_of).collect()
}

fn row_names(rows: &[JsonObject]) -> Vec<String> {
    rows.iter()
        .map(|row| name_of(&Json::Object(row.clone())))
        .collect()
}

fn caller_with_team(team: &str) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert("team_id".to_owned(), JsonData::String(team.to_owned()));
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn caller_without_grants() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

async fn call(
    state: &Arc<ServerState>,
    caller: Option<&AuthContext>,
    uri: &str,
) -> (StatusCode, Json) {
    let mut request = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    if let Some(context) = caller {
        request.extensions_mut().insert(context.clone());
    }
    let response = routes(state).oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, serde_json::from_slice(&bytes).expect("json body"))
}

#[rstest]
#[case::model_info("/model/info")]
#[case::v1("/v1/model/info")]
#[tokio::test]
async fn model_info_answers_both_paths(#[case] path: &str) {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), path).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed_names(&body), vec!["first", "second", "alias-first"]);
}

#[tokio::test]
async fn listing_keeps_the_credential_name() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(&state, Some(&master), "/model/info").await;
    assert_eq!(status, StatusCode::OK);
    let Json::Object(fields) = &body else {
        panic!("object body");
    };
    let Some(Json::List(rows)) = fields.get("data") else {
        panic!("data list");
    };
    let Some(Json::Object(first)) = rows.first() else {
        panic!("first row");
    };
    let Some(Json::Object(params)) = first.get("litellm_params") else {
        panic!("litellm_params object");
    };
    assert_eq!(params.get("litellm_credential_name"), Some(&text("cred-a")));
}

#[tokio::test]
async fn model_info_answers_one_id_and_a_missing_id() {
    let state = state_of(CONFIG);
    let master = master_caller();
    let (status, body) = call(
        &state,
        Some(&master),
        "/model/info?litellm_model_id=id-first",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed_names(&body), vec!["first"]);
    let (status, body) = call(
        &state,
        Some(&master),
        "/model/info?litellm_model_id=missing",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let Json::Object(fields) = &body else {
        panic!("object body");
    };
    let Some(Json::Object(detail)) = fields.get("detail") else {
        panic!("detail object");
    };
    assert_eq!(
        detail.get("error"),
        Some(&text("Model id = missing not found on litellm proxy"))
    );
}

#[test]
fn world_rows_carry_config_params_and_aliases() {
    let state = state_of(CONFIG);
    let world = World::new(&state);
    assert_eq!(world.rows.len(), 2);
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), text("openai/gpt-4o"));
    params.insert("litellm_credential_name".to_owned(), text("cred-a"));
    params.insert("ssl_verify".to_owned(), Json::Bool(false));
    params.insert(
        "timeout".to_owned(),
        Json::Number(Number::from_f64(30.0).expect("timeout")),
    );
    assert_eq!(
        world.rows[0].get("litellm_params"),
        Some(&Json::Object(params.clone()))
    );
    let mut info = JsonObject::new();
    info.insert("id".to_owned(), text("id-first"));
    info.insert(
        "access_groups".to_owned(),
        Json::List(vec![text("group-a")]),
    );
    info.insert("db_model".to_owned(), Json::Bool(false));
    info.insert("member_auto_router".to_owned(), Json::Bool(false));
    assert_eq!(world.rows[0].get("model_info"), Some(&Json::Object(info)));
    let mut second_info = JsonObject::new();
    second_info.insert("id".to_owned(), text("id-second"));
    second_info.insert("db_model".to_owned(), Json::Bool(false));
    second_info.insert("member_auto_router".to_owned(), Json::Bool(false));
    assert_eq!(
        world.rows[1].get("model_info"),
        Some(&Json::Object(second_info))
    );
    assert_eq!(world.aliases.len(), 1);
    assert_eq!(
        world.aliases[0].get("model_name"),
        Some(&text("alias-first"))
    );
    assert_eq!(
        world.aliases[0].get("litellm_params"),
        Some(&Json::Object(params))
    );
}

#[test]
fn deployment_set_keeps_extra_top_level_fields() {
    let state = state_of(CONFIG);
    let world = World::new(&state);
    let mut row = deployment("first", &[("model", "openai/gpt-4o")], &[]);
    row.insert("sdk_model".to_owned(), text("chat"));
    let (catalog, specs) = world.deployment_set(vec![row]).expect("deployments");
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].extra.get("sdk_model"), Some(&text("chat")));
    assert!(catalog.model_names.contains("first"));
}

#[tokio::test]
async fn enrich_merges_the_cost_map_pricing() {
    let state = state_of(CONFIG);
    let world = World::new(&state);
    let enriched = world
        .enrich(deployment("first", &[("model", "gpt-4o")], &[]))
        .await
        .expect("enriched");
    let Some(Json::Object(info)) = enriched.get("model_info") else {
        panic!("model_info object");
    };
    assert!(matches!(
        info.get("input_cost_per_token"),
        Some(Json::Number(_))
    ));
}

#[tokio::test]
async fn scope_returns_rows_without_a_database() {
    let state = state_of(CONFIG);
    let mut world = World::new(&state);
    world.store = None;
    let scoped = world
        .scope(
            vec![deployment("first", &[("model", "gpt-4o")], &[])],
            &caller_without_grants(),
            false,
        )
        .await
        .expect("scoped");
    assert_eq!(row_names(&scoped), vec!["first"]);
}

#[tokio::test]
async fn byok_scope_drops_foreign_teams() {
    let state = state_of(CONFIG);
    let mut world = World::new(&state);
    world.store = Some(Arc::new(PostgresStore { pool: None }));
    let models = vec![
        deployment("foreign", &[("model", "gpt-4o")], &[("team_id", "team-b")]),
        deployment("own", &[("model", "gpt-4o")], &[("team_id", "team-a")]),
        deployment("unscoped", &[("model", "gpt-4o")], &[]),
    ];
    let kept = world
        .without_foreign_byok(models, &caller_with_team("team-a"))
        .await
        .expect("byok rows");
    assert_eq!(row_names(&kept), vec!["own", "unscoped"]);
    assert!(world.database_connected());
}

#[test]
fn database_connected_without_a_store() {
    let state = state_of(CONFIG);
    let mut world = World::new(&state);
    world.store = None;
    assert!(!world.database_connected());
}

#[tokio::test]
async fn hidden_sets_and_callback_visibility() {
    let state = state_of(CONFIG);
    let world = World::new(&state);
    let caller = caller_without_grants();
    assert!(world.hidden_unhealthy(true).await.unwrap().is_empty());
    assert!(
        world
            .hidden_by_callbacks(&caller, &["first".to_owned()])
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        !world
            .row_hidden_by_callbacks(&caller, &deployment("first", &[("model", "gpt-4o")], &[]))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn redact_strips_credentials() {
    let state = state_of(CONFIG);
    let world = World::new(&state);
    let redacted = world
        .redact(deployment(
            "first",
            &[("model", "gpt-4o"), ("api_key", "sk-secret")],
            &[],
        ))
        .await
        .expect("redacted");
    let Some(Json::Object(params)) = redacted.get("litellm_params") else {
        panic!("litellm_params object");
    };
    assert!(params.get("api_key").is_none());
    assert_eq!(params.get("model"), Some(&text("gpt-4o")));
    assert_eq!(redacted.get("model_name"), Some(&text("first")));
}

#[tokio::test]
async fn filter_by_team_without_authorization_answers_forbidden() {
    let state = state_of(CONFIG);
    let mut world = World::new(&state);
    world.store = Some(Arc::new(PostgresStore { pool: None }));
    let error = world
        .filter_by_team(
            vec![deployment("first", &[("model", "gpt-4o")], &[])],
            "team-a",
            &caller_without_grants(),
        )
        .await
        .expect_err("a caller without user or admin rights");
    assert_eq!(error.status, StatusCode::FORBIDDEN);
}
