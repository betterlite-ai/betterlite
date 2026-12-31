use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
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
use crate::api::vector_file_resolution::store_overlay::apply_store_overlay;
use crate::api::vector_file_resolution::team_fallback::team_model_fallback;
use crate::api::vector_file_resolution::{Caller, RoutingDeps, StoreDeps};
use crate::api::vector_file_routes::support::request_facts;
use crate::api::vector_file_routes::tests::support::context;
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::app::inference::router_routing::failure::generic_failure;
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
    let params = serde_json::to_string(&log.litellm_params).unwrap();
    assert!(!params.contains(key));
    let details = serde_json::to_string(&log.model_call_details).unwrap();
    assert!(!details.contains(key));
}

fn credential_server(address: SocketAddr) -> Arc<ServerState> {
    let source = format!(
        "model_list:
  - model_name: vs-group
    model_info: {{id: vs-one}}
    litellm_params: {{model: openai/embedding, litellm_credential_name: files}}
litellm_settings: {{api_base: 'http://{address}', api_key: sk-global}}
credential_list:
  - credential_name: files
    credential_info: {{}}
    credential_values:
      api_key: sk-files
      azure_ad_token: azure-private
      aws_session_token: aws-private
      extra_query: {{limit: 8}}
      extra_headers: {{X-Api-Key: provider-private, X-Trace: files}}"
    );
    configured(&source)
}

#[rstest]
#[case::named(false)]
#[case::deployment(true)]
#[tokio::test]
async fn named_tokens_stay_out_of_both_logs(#[case] deployment: bool) {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = credential_server(mock.address);
    let handle = logging(0.0_f64);
    with_resolution(&state, "vs_a", async {
        let args = if deployment {
            let resolved = hint_overlay(&state, "vs-group").await;
            assert!(!resolved.contains_key("azure_ad_token"));
            assert!(!resolved.contains_key("aws_session_token"));
            resolved
        } else {
            serde_json::from_str(r#"{"vector_store_id":"vs_a","litellm_credential_name":"files"}"#)
                .unwrap()
        };
        let sdk = VectorFileCalls::new(&state);
        Box::pin(sdk.call(FileRoute::List, &args, Some(&handle)))
            .await
            .unwrap();
    })
    .await;
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "GET /vector_stores/vs_a/files?limit=8 HTTP/1.1");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-files")
    );
    assert_private_log(&handle, "azure-private");
    assert_private_log(&handle, "aws-private");
    assert_private_log(&handle, "sk-files");
}

#[rstest]
#[case::direct(false)]
#[case::routed(true)]
#[tokio::test]
async fn model_hint_keeps_private_provider_headers(#[case] routed: bool) {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = credential_server(mock.address);
    let handle = logging(0.0_f64);
    with_resolution(&state, "vs_a", async {
        let args = hint_overlay(&state, "vs-group").await;
        assert!(
            !serde_json::to_string(&args)
                .unwrap()
                .contains("provider-private")
        );
        if routed {
            let plan = MessagesRoute::Router {
                specific_deployment: true,
            };
            planned_list(&state, args, plan, &handle).await;
        } else {
            let sdk = VectorFileCalls::new(&state);
            Box::pin(sdk.call(FileRoute::List, &args, Some(&handle)))
                .await
                .unwrap();
        }
    })
    .await;
    let sent = mock.finish().unwrap().head.to_ascii_lowercase();
    assert!(sent.contains("x-api-key: provider-private"));
    assert!(sent.contains("x-trace: files"));
    assert_private_log(&handle, "provider-private");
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
    with_resolution(&state, "vs_a", async {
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
    with_resolution(&state, "vs_a", async {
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

async fn resolve_file(state: &ServerState, id: &str) -> RequestMap {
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
    let (parts, ()) = HttpRequest::post(format!("/vector_stores/{id}/files"))
        .body(())
        .unwrap()
        .into_parts();
    let body = RequestBody::new();
    let facts = request_facts(&parts, &body);
    let mut args = RequestMap::from([
        ("model".to_owned(), Json::Text("vs-group".to_owned())),
        ("vector_store_id".to_owned(), Json::Text(id.to_owned())),
        ("file_id".to_owned(), Json::Text("file_7".to_owned())),
    ]);
    let resolved = unified_file_routing(&mut args, "file_7", &facts, &caller, &deps)
        .await
        .unwrap();
    assert_eq!(resolved.as_deref(), Some("file_7"));
    assert!(!args.contains_key("api_key"));
    assert_eq!(args["model"], Json::Text("openai/embedding".to_owned()));
    args
}

fn store_server(
    global: SocketAddr,
    deployment: SocketAddr,
    file_params: &str,
    registry: &str,
) -> Arc<ServerState> {
    configured(&format!(
        "model_list:
  - model_name: vs-group
    model_info: {{id: vs-file}}
    litellm_params: {{model: openai/embedding{file_params}}}
  - model_name: store-group
    model_info: {{id: vs-store}}
    litellm_params: {{model: openai/other, api_base: 'http://{deployment}', api_key: sk-other}}
  - model_name: openai/embedding
    model_info: {{id: vs-matching-group}}
    litellm_params: {{model: openai/other, api_base: 'http://{deployment}', api_key: sk-other}}
litellm_settings: {{api_base: 'http://{global}', api_key: sk-global}}
router_settings: {{num_retries: 0}}
{registry}"
    ))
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
    let address = deployment.address;
    let file_params = format!(", api_base: 'http://{address}', api_key: sk-deployment");
    let registry = format!(
        "vector_store_registry:
  - vector_store_name: files
    litellm_params: {{vector_store_id: vs_a, custom_llm_provider: openai, api_base: 'http://{}', api_key: sk-store{model}}}",
        store.address
    );
    let state = store_server(address, address, &file_params, &registry);
    let calls = router_calls(&state).unwrap();
    with_resolution(&state, "vs_a", async {
        let mut args = resolve_file(&state, "vs_a").await;
        assert!(args.contains_key("api_base"));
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
    with_resolution(&state, "vs_a", async {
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

async fn unified_store_args(state: &ServerState, id: &str) -> RequestMap {
    let mut args = resolve_file(state, id).await;
    let deps = StoreDeps {
        managed_store: None,
        registry: None,
        should_lookup_registry: false,
    };
    apply_store_overlay(&mut args, id, &deps).unwrap();
    assert_eq!(
        args["vector_store_id"],
        Json::Text("vs_provider".to_owned())
    );
    args
}

#[rstest]
#[case::deployment("model_id,vs-store;target_model_names,vs-group", "vs-store")]
#[case::first_target("target_model_names,store-group,vs-group", "store-group")]
#[case::same_model("target_model_names,openai/embedding", "openai/embedding")]
#[tokio::test]
async fn unified_store_routes_after_file_resolution(#[case] fields: &str, #[case] model: &str) {
    let file = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let store = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = store_server(file.address, store.address, "", "");
    let id = URL_SAFE_NO_PAD.encode(format!(
        "litellm_proxy:vector_store;{fields};resource_id,vs_provider"
    ));
    let calls = router_calls(&state).unwrap();
    with_resolution(&state, &id, async {
        let args = unified_store_args(&state, &id).await;
        assert_eq!(args["model"], Json::Text(model.to_owned()));
        let hidden = returned(calls.call_types.call(CREATE, args).await.unwrap());
        let Some(Json::Text(name)) = hidden.get("litellm_model_name") else {
            panic!("missing store deployment");
        };
        assert!(name.contains("openai/other"));
    })
    .await;
    let sent = store.finish().unwrap();
    assert_eq!(sent.line, "POST /vector_stores/vs_provider/files HTTP/1.1");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-other")
    );
    assert!(matches!(file.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::model("model", "vs-file")]
#[case::file_model("model", "openai/embedding")]
#[case::store("vector_store_id", "vs_b")]
#[tokio::test]
async fn unified_store_rejects_mismatched_overlay(#[case] field: &str, #[case] value: &str) {
    let mock = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let state = store_server(mock.address, mock.address, "", "");
    let id = URL_SAFE_NO_PAD
        .encode("litellm_proxy:vector_store;model_id,vs-store;resource_id,vs_provider");
    let calls = router_calls(&state).unwrap();
    with_resolution(&state, &id, async {
        let mut args = unified_store_args(&state, &id).await;
        args.insert(field.to_owned(), Json::Text(value.to_owned()));
        let Err(error) = calls.call_types.call(CREATE, args).await else {
            panic!("changed overlay was accepted");
        };
        assert_eq!(generic_failure(error).status(), 400);
    })
    .await;
    assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::list_resolves_store_first(LIST, "GET")]
#[case::create_resolves_file_first(CREATE, "POST")]
#[tokio::test]
async fn model_only_store_keeps_deployment_credentials(#[case] route: &str, #[case] method: &str) {
    let global = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let deployed = serve(reply("200 OK", &HEADERS, OK), Duration::ZERO).unwrap();
    let registry = "vector_store_registry:
  - vector_store_name: files
    litellm_params: {vector_store_id: vs_a, custom_llm_provider: openai, model: store-group}";
    let state = store_server(global.address, deployed.address, "", registry);
    with_resolution(&state, "vs_a", async {
        let args = if route == LIST {
            let resolved = hint_overlay(&state, "store-group").await;
            assert_eq!(resolved["model"], Json::Text("openai/other".to_owned()));
            resolved
        } else {
            let mut file = resolve_file(&state, "vs_a").await;
            apply_configured_store(&state, true, &mut file);
            assert_eq!(file["model"], Json::Text("store-group".to_owned()));
            assert!(!file.contains_key("api_key"));
            assert!(!file.contains_key("api_base"));
            file
        };
        let calls = router_calls(&state).unwrap();
        returned(calls.call_types.call(route, args).await.unwrap());
    })
    .await;
    let sent = deployed.finish().unwrap();
    assert_eq!(
        sent.line,
        format!("{method} /vector_stores/vs_a/files HTTP/1.1")
    );
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-other")
    );
    assert!(matches!(global.finish(), Err(FixtureError::NoRequest)));
}
