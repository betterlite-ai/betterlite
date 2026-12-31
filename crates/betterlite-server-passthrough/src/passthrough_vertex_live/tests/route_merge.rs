use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::source::CatalogSnapshot;

use crate::passthrough_openai_routes::tests::testing::user_key;
use crate::passthrough_vertex_live::registration::live_args;
use crate::passthrough_vertex_live::vertex_live_route;
use crate::vertex_passthrough_auth::tests::support::{LoadRequest, SeenCredentials, loaded};

use super::support::{BIDI, TOKEN, bundled, connected, harness, only_call, record, setup};

#[tokio::test]
async fn route_merge_query_values_win_over_the_record() {
    let mut given = setup(&[]);
    given.router.default_vertex_config = Some(record(
        Some("record-project"),
        Some("us-east1"),
        Some(Json::Text("record-credentials".to_owned())),
    ));
    let live = harness(given);
    let socket = connected();
    let key = user_key().expect("the test key builds");
    let query = live_args("vertex_project=query-project&vertex_location=europe-west4");
    vertex_live_route(&live.deps, &query, &socket, &key)
        .await
        .expect("the route relays");
    assert_eq!(
        live.executor.requests(),
        vec![LoadRequest {
            credentials: SeenCredentials::Text("record-credentials".to_owned()),
            project: Some("query-project".to_owned()),
        }]
    );
    let call = only_call(&live.relay);
    assert_eq!(
        call.target,
        format!("wss://europe-west4-aiplatform.googleapis.com{BIDI}")
    );
}

#[tokio::test]
async fn route_merge_empty_query_values_fall_through_to_the_record() {
    let mut given = setup(&[]);
    given.router.default_vertex_config =
        Some(record(Some("record-project"), Some("us-east1"), None));
    let live = harness(given);
    let key = user_key().expect("the test key builds");
    vertex_live_route(
        &live.deps,
        &live_args("model=&vertex_project=&vertex_location="),
        &connected(),
        &key,
    )
    .await
    .expect("the route relays");
    assert_eq!(
        live.executor.requests(),
        vec![LoadRequest {
            credentials: SeenCredentials::None,
            project: Some("record-project".to_owned()),
        }]
    );
    let call = only_call(&live.relay);
    assert_eq!(
        call.target,
        format!("wss://us-east1-aiplatform.googleapis.com{BIDI}")
    );
}

#[tokio::test]
async fn route_merge_region_comes_from_the_model_only_when_one_is_named() {
    let mut named = setup(&[]);
    named.catalog = bundled();
    let live = harness(named);
    let key = user_key().expect("the test key builds");
    vertex_live_route(
        &live.deps,
        &live_args("model=qwen/qwen3-235b-a22b-instruct-2507-maas&vertex_project=p"),
        &connected(),
        &key,
    )
    .await
    .expect("the route relays");
    let call = only_call(&live.relay);
    assert_eq!(
        call.target,
        format!("wss://aiplatform.googleapis.com{BIDI}")
    );

    let mut unnamed = setup(&[]);
    unnamed.catalog = bundled();
    let plain = harness(unnamed);
    vertex_live_route(
        &plain.deps,
        &live_args("vertex_project=p"),
        &connected(),
        &key,
    )
    .await
    .expect("the route relays");
    let default_call = only_call(&plain.relay);
    assert_eq!(
        default_call.target,
        format!("wss://us-central1-aiplatform.googleapis.com{BIDI}")
    );
}

#[tokio::test]
async fn route_merge_unsupported_configured_region_moves_to_the_model_region() {
    let mut named = setup(&[]);
    named.catalog = bundled();
    let live = harness(named);
    let key = user_key().expect("the test key builds");
    let query = live_args(
        "model=qwen/qwen3-235b-a22b-instruct-2507-maas&vertex_project=p&vertex_location=europe-west4",
    );
    vertex_live_route(&live.deps, &query, &connected(), &key)
        .await
        .expect("the route relays");
    let call = only_call(&live.relay);
    assert_eq!(
        call.target,
        format!("wss://aiplatform.googleapis.com{BIDI}")
    );
}

// the store is read on each socket, so a cost map reload moves the model's region without a restart
#[tokio::test]
async fn route_merge_region_reads_the_reloaded_cost_map() {
    let live = harness(setup(&[]));
    let key = user_key().expect("the test key builds");
    let query = live_args("model=qwen/qwen3-235b-a22b-instruct-2507-maas&vertex_project=p");
    vertex_live_route(&live.deps, &query, &connected(), &key)
        .await
        .expect("the first socket relays");
    live.deps
        .model_cost
        .store(Arc::new(CatalogSnapshot::from(bundled())));
    vertex_live_route(&live.deps, &query, &connected(), &key)
        .await
        .expect("the second socket relays");
    let targets: Vec<String> = live
        .relay
        .calls()
        .iter()
        .map(|call| call.target.clone())
        .collect();
    assert_eq!(
        targets,
        vec![
            format!("wss://us-central1-aiplatform.googleapis.com{BIDI}"),
            format!("wss://aiplatform.googleapis.com{BIDI}"),
        ]
    );
}

#[tokio::test]
async fn route_merge_shares_one_token_state_across_sockets() {
    let mut given = setup(&[]);
    given.loads = vec![Ok(loaded(TOKEN, Some("p")))];
    let live = harness(given);
    let key = user_key().expect("the test key builds");
    let query = live_args("vertex_project=p");
    vertex_live_route(&live.deps, &query, &connected(), &key)
        .await
        .expect("the first socket relays");
    vertex_live_route(&live.deps, &query, &connected(), &key)
        .await
        .expect("the second socket relays");
    assert_eq!(live.executor.load_calls(), 1);
    let bearer = format!("Bearer {TOKEN}");
    let authorizations: Vec<Option<String>> = live
        .relay
        .calls()
        .iter()
        .map(|call| call.custom_headers.get("Authorization").cloned())
        .collect();
    assert_eq!(authorizations, vec![Some(bearer.clone()), Some(bearer)]);
}

#[tokio::test]
async fn route_merge_token_project_comes_back_from_the_token_call() {
    let mut given = setup(&[]);
    given.router.default_vertex_config = Some(record(None, None, None));
    given.loads = vec![Ok(loaded(TOKEN, Some("credential-project")))];
    let live = harness(given);
    let key = user_key().expect("the test key builds");
    vertex_live_route(&live.deps, &live_args(""), &connected(), &key)
        .await
        .expect("the route relays");
    assert_eq!(
        live.executor.requests(),
        vec![LoadRequest {
            credentials: SeenCredentials::None,
            project: None,
        }]
    );
    let call = only_call(&live.relay);
    assert_eq!(
        call.custom_headers
            .get("x-goog-user-project")
            .map(String::as_str),
        Some("credential-project")
    );
}
