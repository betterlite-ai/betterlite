use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_core::api::request_body::JsonObject as RequestBody;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use http::Request as HttpRequest;
use rstest::rstest;

use super::{CREATE, HEADERS, LIST, OK, apply_configured_store, hint_overlay, returned, server};
use crate::api::file_content_route::catalog::ContentGrants;
use crate::api::vector_file_resolution::file_routing::unified_file_routing;
use crate::api::vector_file_resolution::team_fallback::team_model_fallback;
use crate::api::vector_file_resolution::{Caller, RoutingDeps};
use crate::api::vector_file_routes::support::request_facts;
use crate::api::vector_file_routes::tests::support::context;
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::app::inference::router_routing::router_routing;
use crate::app::inference::vector_files::calls::catalog::{FileCatalog, with_resolution};
use crate::app::inference::vector_files::calls::{FileRoute, VectorFileCalls};
use crate::messages_call::plan::{MessagesRoute, plan_messages_route, route_input};
use crate::state::ServerState;

fn configured(source: &str) -> Arc<ServerState> {
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    state
}

fn assert_private_log(handle: &LoggingHandle, key: &str) {
    let log = handle.state.lock().unwrap();
    assert!(log.optional_params.contains_key("vector_store_id"));
    assert!(!log.litellm_params.contains_key("api_key"));
    assert!(!log.litellm_params.contains_key("_vector_file_selection"));
    let details = serde_json::to_string(&log.model_call_details).unwrap();
    assert!(!details.contains(key));
}

async fn planned_list(
    state: &Arc<ServerState>,
    args: RequestMap,
    expected: MessagesRoute,
    handle: &LoggingHandle,
) {
    let calls = Arc::new(router_calls(state).unwrap());
    let routing = router_routing(LIST, Arc::clone(&state.shared.router), calls);
    let data = serde_json::from_value(serde_json::to_value(&args).unwrap()).unwrap();
    let input = route_input(LIST, &data, false, None);
    let plan = plan_messages_route(&input, Some(routing.as_ref()));
    assert_eq!(plan, expected);
    if plan == MessagesRoute::Direct {
        let sdk = VectorFileCalls::new(state);
        Box::pin(sdk.call(FileRoute::List, &args, Some(handle)))
            .await
            .unwrap();
        return;
    }
    let MessagesRoute::Router {
        specific_deployment,
    } = plan
    else {
        panic!("the provider model should route through the table");
    };
    routing
        .route_call(data, specific_deployment, Some(Arc::clone(&handle.state)))
        .await
        .unwrap();
}

#[tokio::test]
async fn key_only_hint_routes_by_id_without_logging_credentials() {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let source = format!(
        "model_list:
  - model_name: vs-group
    model_info: {{id: vs-one}}
    litellm_params: {{model: openai/embedding, api_key: sk-selected}}
litellm_settings: {{api_base: 'http://{}', api_key: sk-global}}
router_settings: {{num_retries: 0}}",
        mock.address
    );
    let state = configured(&source);
    let handle = logging(3.0_f64);
    with_resolution(async {
        let args = hint_overlay(&state, "vs-group").await;
        assert!(!args.contains_key("api_base"));
        let expected = MessagesRoute::Router {
            specific_deployment: true,
        };
        planned_list(&state, args, expected, &handle).await;
    })
    .await;
    let sent = mock.finish().unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-selected")
    );
    assert_private_log(&handle, "sk-selected");
}

async fn team_list(state: &ServerState, names: &str) -> RequestMap {
    let catalog = FileCatalog::from_state(state).unwrap();
    let deps = RoutingDeps {
        catalog: Some(&catalog),
        grants: &ContentGrants::<FileCatalog>::Configured {
            max_recurse_depth: 5,
        },
        managed_files: None,
        require_managed_files: false,
    };
    let auth = context(&format!(r#"{{"models":{names},"team_models":{names}}}"#));
    let caller = Caller {
        principal: &auth.principal,
        auth: auth.principal.source_key.0.as_ref().unwrap(),
    };
    let mut args = serde_json::from_str(r#"{"model":"","vector_store_id":"vs_a"}"#).unwrap();
    team_model_fallback(&mut args, Some(&caller), &deps)
        .await
        .unwrap();
    args
}

#[rstest]
#[case::ambiguous(r#"["first","second"]"#, "", "sk-default", MessagesRoute::Direct)]
#[case::unique(r#"["first"]"#, "openai/embedding", "sk-first", MessagesRoute::Router { specific_deployment: false })]
#[tokio::test]
async fn only_applied_team_credentials_reach_list(
    #[case] names: &str,
    #[case] model: &str,
    #[case] expected: &str,
    #[case] plan: MessagesRoute,
) {
    let provider = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let direct = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let endpoint = provider.address;
    let source = format!(
        "model_list:
  - model_name: first
    model_info: {{id: vs-first}}
    litellm_params: {{model: openai/embedding, api_base: 'http://{endpoint}', api_key: sk-first}}
  - model_name: second
    model_info: {{id: vs-second}}
    litellm_params: {{model: openai/embedding, api_base: 'http://{endpoint}', api_key: sk-second}}
litellm_settings: {{api_base: 'http://{}', api_key: sk-default}}
router_settings: {{num_retries: 0}}",
        direct.address
    );
    let state = configured(&source);
    with_resolution(async {
        let args = team_list(&state, names).await;
        assert_eq!(args["model"], Json::Text(model.to_owned()));
        let handle = logging(0.0_f64);
        planned_list(&state, args, plan, &handle).await;
        assert_private_log(&handle, expected);
    })
    .await;
    let (selected, unused) = if model.is_empty() {
        (direct, provider)
    } else {
        (provider, direct)
    };
    assert!(matches!(unused.finish(), Err(FixtureError::NoRequest)));
    let sent = selected.finish().unwrap();
    let auth = format!("authorization: bearer {expected}");
    assert!(sent.head.to_ascii_lowercase().contains(&auth));
}

async fn resolve_file(state: &ServerState) -> RequestMap {
    let catalog = FileCatalog::from_state(state).unwrap();
    let deps = RoutingDeps {
        catalog: Some(&catalog),
        grants: &ContentGrants::<FileCatalog>::Configured {
            max_recurse_depth: 5,
        },
        managed_files: None,
        require_managed_files: false,
    };
    let auth = context(r#"{"models":["vs-group"]}"#);
    let caller = Caller {
        principal: &auth.principal,
        auth: auth.principal.source_key.0.as_ref().unwrap(),
    };
    let (parts, ()) = HttpRequest::post("/vector_stores/vs_a/files")
        .body(())
        .unwrap()
        .into_parts();
    let body = RequestBody::new();
    let facts = request_facts(&parts, &body);
    let mut args =
        serde_json::from_str(r#"{"model":"vs-group","vector_store_id":"vs_a","file_id":"file_7"}"#)
            .unwrap();
    let resolved = unified_file_routing(&mut args, "file_7", &facts, &caller, &deps)
        .await
        .unwrap();
    assert_eq!(resolved.as_deref(), Some("file_7"));
    assert!(args.contains_key("api_base"));
    assert!(!args.contains_key("api_key"));
    args
}

fn store_server(deployed: SocketAddr, store: SocketAddr, model: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:
  - model_name: vs-group
    model_info: {{id: vs-file}}
    litellm_params: {{model: openai/embedding, api_base: 'http://{deployed}', api_key: sk-deployment}}
  - model_name: store-group
    model_info: {{id: vs-store}}
    litellm_params: {{model: openai/other, api_base: 'http://{deployed}', api_key: sk-other}}
router_settings: {{num_retries: 0}}
vector_store_registry:
  - vector_store_name: files
    litellm_params: {{vector_store_id: vs_a, custom_llm_provider: openai, api_base: 'http://{store}', api_key: sk-store{model}}}"
    );
    configured(&source)
}

#[rstest]
#[case::configured(false, "", "openai/embedding")]
#[case::live_with_model(true, ", model: store-group", "openai/other")]
#[tokio::test]
async fn store_credentials_override_file_resolution(
    #[case] live: bool,
    #[case] model: &str,
    #[case] chosen: &str,
) {
    let deployment = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let store = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = store_server(deployment.address, store.address, model);
    let calls = router_calls(&state).unwrap();
    with_resolution(async {
        let mut args = resolve_file(&state).await;
        apply_configured_store(&state, live, &mut args);
        let hidden = returned(calls.call_types.call(CREATE, args).await.unwrap());
        let Some(Json::Text(name)) = hidden.get("litellm_model_name") else {
            panic!("missing deployment name");
        };
        assert!(name.contains(chosen));
    })
    .await;
    assert!(matches!(deployment.finish(), Err(FixtureError::NoRequest)));
    let sent = store.finish().unwrap();
    assert_eq!(sent.line, "POST /vector_stores/vs_a/files HTTP/1.1");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-store")
    );
    assert!(!sent.head.contains("sk-deployment"));
}

#[rstest]
#[case::create(FileRoute::Create)]
#[case::list(FileRoute::List)]
#[case::retrieve(FileRoute::Retrieve)]
#[case::content(FileRoute::Content)]
#[case::update(FileRoute::Update)]
#[case::delete(FileRoute::Delete)]
#[tokio::test]
async fn resolved_key_only_reaches_provider(#[case] route: FileRoute) {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = server(mock.address, mock.address, "");
    let handle = logging(0.0_f64);
    let sdk = VectorFileCalls::new(&state);
    with_resolution(async {
        let mut args = hint_overlay(&state, "vs-group").await;
        args.insert("file_id".to_owned(), Json::Text("file_7".to_owned()));
        args.insert("attributes".to_owned(), Json::Object(RequestMap::new()));
        Box::pin(sdk.call(route, &args, Some(&handle)))
            .await
            .unwrap();
    })
    .await;
    let sent = mock.finish().unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-deployment")
    );
    assert_private_log(&handle, "sk-deployment");
}
