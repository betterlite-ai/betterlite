use std::{collections::BTreeMap, sync::Arc, time::Duration};

use axum::{Extension, Router, http::StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::Provider;
use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use rstest::rstest;

use super::{
    EMBEDDING_ANSWER, adapters, assert_mock, caller_through_key_stage, config_for, installed, post,
    resolve, state_for,
};
use crate::proxy_router::tests::router_over;
use crate::routes::chat::call_hooks::tests::{exchanged, hooked_app, json, posted};
use crate::routes::embeddings::vertex::spec_adapter;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;

#[tokio::test]
async fn embedding_reads_a_reloaded_model_alias() {
    let rows = "- {model_name: emb, model_info: {id: first}, litellm_params: {model: huggingface/a/b, mock_response: [1]}}
- {model_name: other, model_info: {id: second}, litellm_params: {model: huggingface/c/d, mock_response: [2]}}";
    let state = installed(rows, rows);
    let updated = config_for("router_settings: {model_group_alias: {public: other}}");
    let entries = serde_saphyr::from_str(rows).unwrap();
    let replacement = router_over(&updated, entries);
    let router = state.shared.router.get().unwrap();
    *router.indexes.write().unwrap() = replacement.indexes_snapshot();
    let request = r#"{"model":"public","input":"hello"}"#;
    assert_mock(adapters::routes(state), request, "second", &[2.0]).await;
}

#[rstest]
#[case::prefix("{model: my-llm/my-model}")]
#[case::declared("{model: my-model, custom_llm_provider: my-llm}")]
fn admitted_embedding_resolves_a_registered_provider(#[case] params: &str) {
    let source = "litellm_settings:\n  custom_provider_map:\n  - {provider: my-llm, custom_handler: local.handler}";
    let state = state_for(&config_for(source));
    let spec = DeploymentSpec::new(
        "emb".to_owned(),
        serde_saphyr::from_str(params).unwrap(),
        serde_saphyr::from_str("{id: registered}").unwrap(),
        JsonObject::new(),
        String::new,
    )
    .unwrap();
    let (row, _) = resolve(&state, &spec).unwrap();
    assert_eq!(row.model_id, "registered");
    assert_eq!(
        row.provider,
        Provider::Unsupported {
            model: "my-llm/my-model".to_owned()
        }
    );
}

#[rstest]
#[case::task("input_type: true", "input_type")]
#[case::wait("wait_for_model: invalid", "wait_for_model")]
#[case::top_k("top_k: [3]", "top_k")]
fn invalid_embedding_defaults_name_the_field(#[case] option: &str, #[case] field: &str) {
    let source = format!(
        "model_list:\n- model_name: emb\n  litellm_params: {{model: huggingface/org/embed, {option}}}"
    );
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let error = loader.load(&source).unwrap_err();
    assert!(error.to_string().contains(field), "{error}");
}

#[test]
fn embedding_default_debug_redacts_configured_headers() {
    let config = config_for(
        "model_list:\n- model_name: emb\n  litellm_params: {model: huggingface/org/embed, headers: {authorization: private}}",
    );
    let defaults = &config.sections.deployment_request_params.embeddings[0];
    assert_eq!(format!("{defaults:?}"), "EmbeddingDefaults");
}

#[rstest]
#[case::declared("{model: org/embed, custom_llm_provider: huggingface}", Some("hub"))]
#[case::prefixed(
    "{model: huggingface/org/embed, custom_llm_provider: huggingface}",
    Some("hub")
)]
#[case::inferred(
    "{model: amazon.titan-embed-text-v2:0, custom_llm_provider: ''}",
    Some("bedrock")
)]
#[case::legacy("{model: openai/text-embedding-3-small}", None)]
fn spec_adapter_respects_the_declared_provider(
    #[case] params: &str,
    #[case] expected: Option<&str>,
) {
    let state = state_for(&config_for(""));
    let spec = DeploymentSpec::new(
        "emb".to_owned(),
        serde_saphyr::from_str(params).unwrap(),
        JsonObject::new(),
        JsonObject::new(),
        String::new,
    )
    .unwrap();
    let adapter = spec_adapter(&spec, &state.executor.model_cost);
    match (adapter, expected) {
        (Some(Adapter::HuggingFace), Some("hub"))
        | (Some(Adapter::Bedrock), Some("bedrock"))
        | (None, None) => {}
        (other, _) => panic!("unexpected adapter selection, present={}", other.is_some()),
    }
}

#[rstest]
#[case::configured("", (true, 7), "configured", 1.1_f64, true)]
#[case::overridden(r#", "input_type":"rerank", "wait_for_model":false, "top_k":0, "repetition_penalty":1.2,"extra_headers":{"x-priority":"request"}"#, (false, 0), "request", 1.2_f64, true)]
#[case::null(
    r#", "input_type":null, "wait_for_model":null, "top_k":null, "extra_headers":null"#,
    (true, 7),
    "configured",
    1.1_f64,
    true
)]
#[case::startup("", (true, 7), "configured", 1.1_f64, false)]
#[tokio::test]
async fn hub_merges_selected_defaults_and_headers(
    #[case] overrides: &str,
    #[case] expected_options: (bool, u32),
    #[case] priority: &str,
    #[case] penalty: f64,
    #[case] catalog: bool,
) {
    let (wait, top_k) = expected_options;
    let upstream = serve(reply("200 OK", &[], "[[0.25,0.5]]"), Duration::ZERO).unwrap();
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: huggingface/org/embed, api_base: http://{}/hub, api_key: own, input_type: feature-extraction, wait_for_model: true, top_k: 7, repetition_penalty: 1.1, headers: {{x-configured: 'yes', x-priority: base}}, extra_headers: {{x-priority: configured}}}}",
        upstream.address
    );
    let state = if catalog {
        installed(&list, &list)
    } else {
        state_for(&config_for(&format!("model_list:\n{list}")))
    };
    let body = format!(r#"{{"model":"emb","input":["query","document"]{overrides}}}"#);
    let _answer = post(adapters::routes(state), &body, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /hub HTTP/1.1");
    assert!(sent.head.contains("x-configured: yes"), "{}", sent.head);
    assert!(sent.head.contains(&format!("x-priority: {priority}")));
    let options: JsonValue = serde_json::from_str(&sent.body).unwrap();
    let inputs = if wait {
        json!(["query", "document"])
    } else {
        json!({"query":"query","texts":["document"]})
    };
    assert_eq!(options["inputs"], inputs);
    assert_eq!(options["options"]["wait_for_model"], wait);
    assert_eq!(options["parameters"]["top_k"], top_k);
    assert_eq!(options["parameters"]["repetition_penalty"], penalty);
    assert!(options.get("input_type").is_none());
}

#[rstest]
#[case::startup(false, "", 256)]
#[case::catalog(true, "", 256)]
#[case::overridden(true, r#", "dimensions":512"#, 512)]
#[tokio::test]
async fn titan_uses_the_selected_dimensions(
    #[case] catalog: bool,
    #[case] overrides: &str,
    #[case] dimensions: u32,
) {
    let reply_body = r#"{"embedding":[0.25,0.5],"inputTextTokenCount":1}"#;
    let upstream = serve(reply("200 OK", &[], reply_body), Duration::ZERO).unwrap();
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: 'bedrock/amazon.titan-embed-text-v2:0', dimensions: 256, api_base: http://{}, aws_region_name: eu-west-1, aws_access_key_id: route-access, aws_secret_access_key: route-secret}}",
        upstream.address
    );
    let state = if catalog {
        installed(&list, &list)
    } else {
        state_for(&config_for(&format!("model_list:\n{list}")))
    };
    let body = format!(r#"{{"model":"emb","input":"hello"{overrides}}}"#);
    let _answer = post(adapters::routes(state), &body, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    let options: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(options["dimensions"], dimensions);
}

#[rstest]
#[case::startup(false)]
#[case::router(true)]
#[tokio::test]
async fn hub_resolves_environment_defaults(#[case] catalog: bool) {
    let upstream = serve(reply("200 OK", &[], "[[0.25,0.5]]"), Duration::ZERO).unwrap();
    let rows = format!(
        "- model_name: emb\n  litellm_params: {{model: huggingface/org/embed, api_base: http://{}/hub, api_key: own, input_type: feature-extraction, wait_for_model: os.environ/EMBED_WAIT, use_cache: false}}",
        upstream.address
    );
    let loader = ConfigLoader {
        lookup: BTreeMap::from([("EMBED_WAIT".to_owned(), "off".to_owned())]),
    };
    let config = loader.load(&format!("model_list:\n{rows}")).unwrap();
    let (chat, shared) = executor_and_shared(&config, loader.lookup, None);
    if catalog {
        let materialized = rows.replace("os.environ/EMBED_WAIT", "'off'");
        let entries = serde_saphyr::from_str(&materialized).unwrap();
        assert!(shared.router.install(router_over(&config, entries)));
    }
    let state = Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(shared)));
    let _answer = post(adapters::routes(state), adapters::TEXT, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    let body: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(body["inputs"], "hello");
    assert_eq!(
        body["options"],
        json!({"wait_for_model": false, "use_cache": false})
    );
}

#[rstest]
#[case::hub("huggingface/org/embed", "      input_type: feature-extraction\n", json!(["hello"]))]
#[case::openai("openai/text-embedding-3-small", "", json!([[15339]]))]
#[case::foundry("embed", "      custom_llm_provider: azure_ai\n", json!(["hello"]))]
#[tokio::test]
async fn pre_call_hook_sees_the_provider_input(
    #[case] model: &str,
    #[case] defaults: &str,
    #[case] input: JsonValue,
) {
    let reply_body = if model.starts_with("huggingface/") {
        "[[0.25,0.5]]"
    } else {
        EMBEDDING_ANSWER
    };
    let upstream = serve(reply("200 OK", &[], reply_body), Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app(model, upstream.address, defaults).await;
    let request = posted("/v1/embeddings", r#"{"model":"routed","input":[[15339]]}"#);
    let result = exchanged(app, request, upstream).await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.body);
    let calls = test.hooks.pre_call_data();
    let data = calls.first().unwrap().as_ref().unwrap();
    assert_eq!(data.get("input"), Some(&input));
    if model == "embed" {
        let sent: JsonValue = serde_json::from_str(&result.sent).unwrap();
        assert_eq!(sent["input"], input);
    }
}

const GLOBAL: &str = "- {model_name: 'emb-*', model_info: {id: global}, litellm_params: {model: 'huggingface/org/*', weight: 0, mock_response: [1]}}";
const PRIVATE: &str = "- {model_name: internal, model_info: {id: private, team_id: blue, team_public_model_name: served}, litellm_params: {model: huggingface/org/team, weight: 1, mock_response: [2]}}";
const RED: &str = r#"{"team_id":"red"}"#;

fn catalog_app(rows: &str, settings: &str, auth: &str) -> Router {
    let config = config_for(&format!("model_list:\n{rows}\n{settings}"));
    let (chat, shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let entries = serde_saphyr::from_str(rows).unwrap();
    assert!(shared.router.install(router_over(&config, entries)));
    let state = Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(shared)));
    adapters::routes(state).layer(Extension(caller_through_key_stage(auth)))
}

#[tokio::test]
async fn routing_group_excludes_other_teams() {
    let global = GLOBAL
        .replace("emb-*", "regular")
        .replace("org/*", "org/global");
    let rows = format!("{global}\n{PRIVATE}");
    let settings = "router_settings:\n  routing_groups:\n  - {group_name: group, models: [regular, internal], routing_strategy: simple-shuffle}";
    let app = catalog_app(&rows, settings, RED);
    assert_mock(
        app,
        r#"{"model":"group","input":"hello"}"#,
        "global",
        &[1.0],
    )
    .await;
}

#[rstest]
#[case::wildcard("")]
#[case::blocked_wildcard(", blocked: true")]
#[tokio::test]
async fn explicit_embedding_id_precedes_a_wildcard(#[case] info: &str) {
    let wildcard = GLOBAL.replace("id: global", &format!("id: global{info}"));
    let pinned = "- {model_name: regular, model_info: {id: emb-pinned}, litellm_params: {model: huggingface/org/pinned, mock_response: [2]}}";
    let rows = format!("{wildcard}\n{pinned}");
    let app = catalog_app(&rows, "", RED);
    let request = r#"{"model":"emb-pinned","input":"hello"}"#;
    assert_mock(app, request, "emb-pinned", &[2.0]).await;
}

#[tokio::test]
async fn registered_embedding_name_precedes_a_matching_id() {
    let rows = "- {model_name: emb, model_info: {id: named}, litellm_params: {model: huggingface/org/named, mock_response: [1]}}
- {model_name: other, model_info: {id: emb}, litellm_params: {model: huggingface/org/pinned, mock_response: [2]}}";
    let app = catalog_app(rows, "", RED);
    assert_mock(app, adapters::TEXT, "named", &[1.0]).await;
}
