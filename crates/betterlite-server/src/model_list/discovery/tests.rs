#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::ready;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::routing::get;
use axum::{Router, serve};
use betterlite_auth::auth_model_lists::access_groups::AccessGroupScope;
use betterlite_auth::auth_model_lists::complete_list::{
    ListingFlags, ListingRequest, get_complete_model_list,
};
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels as _;
use betterlite_auth::auth_model_lists::wildcard::{ExpansionContext, WildcardError};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_listing::access::ListingRouter as _;
use betterlite_server_management::model_listing::available::AvailableModelsRequest;
use indexmap::IndexMap;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::replay::{MAX_OCCURRENCES, MAX_REPLAY_BYTES};
use super::{Batch, Execution, Listing};
use crate::model_list::Grants;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;
use crate::state::auth_model_lists::deployments::RouterListing;

#[tokio::test(flavor = "multi_thread")]
async fn defers_partial_inference() {
    let mut config = empty_config();
    config.sections.available_models.check_provider_endpoint = true;
    config.environment_variables = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), None),
        ("AZURE_API_KEY".to_owned(), None),
    ]);
    let state = state_for(&config);
    let listing = Listing::from(&state.auth_model_lists.providers);
    // Azure contributes a name immediately while OpenAI still needs an endpoint answer.
    assert_eq!(listing.valid_models(None, None), Some(Vec::new()));
    assert!(listing.resolve(Execution::Worker).await.unwrap());
    assert_eq!(listing.valid_models(None, None).unwrap(), ["Azure-LLM"]);

    let over = Listing::from(&state.auth_model_lists.providers);
    over.batch.lock().unwrap().occurrences = MAX_OCCURRENCES;
    assert_eq!(over.valid_models(None, None), Some(Vec::new()));
    assert!(matches!(
        over.resolve(Execution::Worker).await,
        Err(WildcardError::Lookup)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn inferred_wildcards_share_list() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let state = inference_state(&format!("http://{}", listener.local_addr().unwrap()));
    let app = Router::new().route(
        "/models",
        get(|| async {
            r#"{"data":[{"id":"two"},{"id":"one"},{"id":"lemonade/one*"},{"id":"lemonade/two*"}]}"#
        }),
    );
    let mut server = JoinSet::new();
    server.spawn(async move { serve(listener, app).await.unwrap() });
    let listing = Listing::from(&state.auth_model_lists.providers);
    let names = inferred_names(&listing).await.unwrap();
    server.shutdown().await;
    assert_eq!(
        names,
        [
            "lemonade/two",
            "lemonade/one",
            "lemonade/one",
            "lemonade/two"
        ]
    );
    let warm = Listing::from(&state.auth_model_lists.providers);
    warm.batch.lock().unwrap().bytes = MAX_REPLAY_BYTES;
    assert!(matches!(
        inferred_names(&warm).await,
        Err(WildcardError::Lookup)
    ));
    let batch = listing.batch.lock().unwrap();
    assert_eq!(batch.occurrences, 3);
    assert_eq!(batch.shared.len(), 1);
    let answers = batch.answers.values().next().unwrap();
    assert_eq!(answers.len(), 3);
    assert!(
        answers
            .iter()
            .all(|answer| Arc::ptr_eq(answer, answers.front().unwrap()))
    );
}

async fn inferred_names(listing: &Listing<'_>) -> Result<Vec<String>, WildcardError> {
    let context = ExpansionContext {
        providers: listing,
        credentials: &CredentialSnapshot::default(),
        deployments: None,
    };
    let request = ListingRequest {
        key_models: &[],
        team_models: &[],
        user_model: None,
        team_id: None,
        model_access_groups: &IndexMap::new(),
        flags: ListingFlags {
            infer_model_from_keys: true,
            return_wildcard_routes: false,
            groups: AccessGroupScope::default(),
        },
    };
    listing
        .expand(Execution::Worker, || {
            ready(get_complete_model_list(&[], &request, &context))
        })
        .await
}

#[test]
fn replay_charges_distinct_lists() {
    let models = vec!["one".to_owned(), "two".to_owned()];
    let bytes = size_of_val(models.as_slice()).saturating_add(6);
    // Leave exactly one answer's worth of the 64 MiB budget.
    let mut batch = Batch {
        pending: Vec::new(),
        replay: BTreeMap::new(),
        answers: BTreeMap::new(),
        shared: BTreeSet::new(),
        bytes: 0x0400_0000_usize.saturating_sub(bytes),
        occurrences: 0,
    };
    let first = batch.share(models.clone()).unwrap();
    assert_eq!(batch.bytes, MAX_REPLAY_BYTES);
    assert!(Arc::ptr_eq(&first, &batch.share(models).unwrap()));
    assert!(matches!(
        batch.share(vec!["two".to_owned(), "one".to_owned()]),
        Err(WildcardError::Lookup)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_bounds_parameters() {
    let state = inference_state("http://127.0.0.1");
    let fields =
        serde_json::from_str(r#"{"model":"m","api_base":"b","api_key":"k","api_version":"v"}"#)
            .unwrap();
    let params = ModelParameters::parse(&fields).unwrap();
    let listing = Listing::from(&state.auth_model_lists.providers);
    listing.batch.lock().unwrap().bytes = MAX_REPLAY_BYTES.saturating_sub(4);
    assert_eq!(
        listing.valid_models(Some("openai"), Some(&params)),
        Some(Vec::new())
    );
    assert_eq!(listing.batch.lock().unwrap().bytes, MAX_REPLAY_BYTES);
    assert_eq!(listing.batch.lock().unwrap().pending.len(), 1);

    let over = Listing::from(&state.auth_model_lists.providers);
    over.batch.lock().unwrap().bytes = MAX_REPLAY_BYTES.saturating_sub(3);
    assert_eq!(
        over.valid_models(Some("openai"), Some(&params)),
        Some(Vec::new())
    );
    assert!(over.batch.lock().unwrap().pending.is_empty());
    assert!(matches!(
        over.resolve(Execution::Worker).await,
        Err(WildcardError::Lookup)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_limits_pending_rows() {
    let state = inference_state("http://127.0.0.1");
    let listing = Listing::from(&state.auth_model_lists.providers);
    listing.batch.lock().unwrap().occurrences = MAX_OCCURRENCES.saturating_sub(1);
    assert_eq!(listing.valid_models(Some("openai"), None), Some(Vec::new()));
    assert_eq!(listing.batch.lock().unwrap().pending.len(), 1);
    assert_eq!(listing.valid_models(Some("openai"), None), Some(Vec::new()));
    assert_eq!(listing.batch.lock().unwrap().pending.len(), 1);
    assert!(matches!(
        listing.resolve(Execution::Worker).await,
        Err(WildcardError::Lookup)
    ));
}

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
