#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::routing::get;
use axum::{Router, serve};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_listing::access::ListingRouter as _;
use betterlite_server_management::model_listing::available::AvailableModelsRequest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::model_list::Grants;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::state::auth_model_lists::deployments::RouterListing;

#[tokio::test(flavor = "multi_thread")]
async fn inferred_wildcard_discovers_row() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let app = inference_endpoints(&calls);
    let mut server = JoinSet::new();
    server.spawn(async move { serve(listener, app).await.unwrap() });
    let state = inference_state(&base);
    let live = RouterListing::current(&state.shared.router).unwrap();
    assert!(live.model_names().is_empty());
    let fields = serde_json::from_str(r#"{"team_id":"red"}"#).unwrap();
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let mut request = AvailableModelsRequest::default();
    request.flags.infer_model_from_keys = true;
    let grants = Grants {
        state: &state,
        auth: &auth,
        router: Some(&live),
        expanded: false,
        request,
    };
    let cold = grants.names().await.unwrap();
    assert_eq!(cold, ["lemonade/listed"]);
    assert_eq!(grants.names().await.unwrap(), cold);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    server.shutdown().await;
}

// Only the inferred name reaches this team deployment. It is absent from the global router names.
fn inference_state(base: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("LEMONADE_API_BASE".to_owned(), base.to_owned())]),
    }
    .load(&format!(
        "litellm_settings: {{check_provider_endpoint: true}}
environment_variables: {{LEMONADE_API_KEY: sk-test}}
model_list:
  - model_name: lemonade/*
    litellm_params: {{model: lemonade/*, api_base: '{base}/row'}}
    model_info: {{id: '*'}}
"
    ))
    .unwrap();
    let state = state_for(&config);
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    let info = &mut parts.entries.first_mut().unwrap().model_info;
    info.insert("team_id".to_owned(), Json::Text("red".to_owned()));
    info.insert(
        "team_public_model_name".to_owned(),
        Json::Text("lemonade/*".to_owned()),
    );
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

fn inference_endpoints(calls: &Arc<AtomicUsize>) -> Router {
    let inferred = Arc::clone(calls);
    let row = Arc::clone(calls);
    Router::new()
        .route(
            "/models",
            get(move || async move {
                inferred.fetch_add(1, Ordering::Relaxed);
                r#"{"data":[{"id":"*"}]}"#
            }),
        )
        .route(
            "/row/models",
            get(move || async move {
                row.fetch_add(1, Ordering::Relaxed);
                r#"{"data":[{"id":"listed"}]}"#
            }),
        )
}
