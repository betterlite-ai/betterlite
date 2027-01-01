use std::{collections::BTreeMap, sync::Arc, time::Duration};

use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::model_registration::JsonObject;
use betterlite_provider::provider::embedding::Adapter;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use rstest::rstest;

use super::{
    EMBEDDING_ANSWER, adapters, assert_mock, config_for, installed, post, resolve, state_for,
};
use crate::proxy_router::tests::router_over;
use crate::routes::chat::call_hooks::tests::{exchanged, hooked_app, json, posted};
use crate::routes::embeddings::tests::router_logging_calls::routed_app;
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
    assert_mock(adapters::routes(state), request, "second", &[2.0_f64]).await;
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
fn resolved_adapter_respects_the_declared_provider(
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
    let (row, _settings) = resolve(&state, &spec).unwrap();
    let adapter = Adapter::select(&row, &state.executor.model_cost).map(|(adapter, _)| adapter);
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
        "- model_name: emb\n  litellm_params: {{model: huggingface/org/embed, api_base: http://{}/hub, api_key: own, input_type: feature-extraction, wait_for_model: true, top_k: 7, min_length: 2, max_length: 10, max_time: 1.5, repetition_penalty: 1.1, headers: {{x-configured: 'yes', x-priority: base}}, extra_headers: {{x-priority: configured}}}}",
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
    assert_eq!(options["parameters"]["min_length"], 2_i32);
    assert_eq!(options["parameters"]["max_length"], 10_i32);
    assert_eq!(options["parameters"]["max_time"], 1.5_f64);
    assert_eq!(options["parameters"]["repetition_penalty"], penalty);
    assert!(options.get("input_type").is_none());
}

async fn outbound_body(
    params: &str,
    selected: &str,
    startup_options: Option<&str>,
    overrides: &str,
    response: &str,
) -> JsonValue {
    let upstream = serve(reply("200 OK", &[], response), Duration::ZERO).unwrap();
    let rows = |options: &str| {
        format!(
            "- model_name: emb\n  litellm_params: {{{params}, api_base: http://{}, api_key: own, {options}}}",
            upstream.address
        )
    };
    let active = rows(selected);
    let state = startup_options.map_or_else(
        || state_for(&config_for(&format!("model_list:\n{active}"))),
        |startup| installed(&rows(startup), &active),
    );
    let request = format!(r#"{{"model":"emb","input":"hello"{overrides}}}"#);
    let _answer = post(adapters::routes(state), &request, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    serde_json::from_str(&sent.body).unwrap()
}

#[rstest]
#[case::startup(None, "", 128)]
#[case::catalog(Some("truncate: 64"), "", 128)]
#[case::null(Some("truncate: 64"), r#","truncate":null"#, 128)]
#[case::override_zero(Some("truncate: 64"), r#","truncate":0"#, 0)]
#[tokio::test]
async fn hub_integer_truncate(
    #[case] stale: Option<&str>,
    #[case] overrides: &str,
    #[case] expected: i64,
) {
    let params = "model: huggingface/org/embed, input_type: feature-extraction";
    let body = outbound_body(params, "truncate: 128", stale, overrides, "[[0.25,0.5]]").await;
    let expected_body = JsonValue::from_iter([
        ("inputs", JsonValue::from("hello")),
        ("truncate", JsonValue::from(expected)),
    ]);
    assert_eq!(body, expected_body);
}

struct NativeOptions {
    params: &'static str,
    selected: &'static str,
    stale: &'static str,
    response: &'static str,
    path: &'static str,
}

const TITAN: NativeOptions = NativeOptions {
    params: "model: 'bedrock/amazon.titan-embed-text-v2:0', aws_region_name: eu-west-1",
    selected: "embeddingTypes: [binary]",
    stale: "embeddingTypes: [float, binary]",
    response: r#"{"embedding":[0.25,0.5],"inputTextTokenCount":1}"#,
    path: "/embeddingTypes",
};
const TITAN_BOTH: NativeOptions = NativeOptions {
    selected: "encoding_format: float, embeddingTypes: [binary]",
    ..TITAN
};
const ASYNC_TITAN: NativeOptions = NativeOptions {
    params: "model: 'bedrock/async_invoke/amazon.titan-embed-text-v2:0', aws_region_name: eu-west-1",
    ..TITAN_BOTH
};
const TITAN_FORMAT: NativeOptions = NativeOptions {
    selected: "encoding_format: float",
    ..TITAN
};
const NOVA: NativeOptions = NativeOptions {
    params: "model: bedrock/amazon.nova-2-multimodal-embed-v1, aws_region_name: eu-west-1",
    selected: "embeddingPurpose: TEXT_RETRIEVAL, embeddingDimension: 384",
    stale: "embeddingPurpose: CLUSTERING, embeddingDimension: 256",
    response: r#"{"embeddings":[{"embedding":[0.25,0.5]}]}"#,
    path: "/singleEmbeddingParams/embeddingPurpose",
};
const FLOAT: &str = r#","embeddingTypes":["float"]"#;
const CLASSIFY: &str = r#","embeddingPurpose":"CLASSIFICATION""#;

#[rstest]
#[case::titan_startup(&TITAN, false, "", json!(["binary"]))]
#[case::titan_catalog(&TITAN, true, "", json!(["binary"]))]
#[case::titan_startup_override(&TITAN, false, FLOAT, json!(["float"]))]
#[case::titan_catalog_override(&TITAN, true, FLOAT, json!(["float"]))]
#[case::titan_null(&TITAN, true, r#","embeddingTypes":null"#, json!(["binary"]))]
#[case::titan_both_startup(&TITAN_BOTH, false, "", json!(["binary"]))]
#[case::titan_both_catalog(&TITAN_BOTH, true, "", json!(["binary"]))]
#[case::titan_both_override(&TITAN_BOTH, true, r#","embeddingTypes":["binary","float"]"#, json!(["binary","float"]))]
#[case::nova_startup(&NOVA, false, "", json!("TEXT_RETRIEVAL"))]
#[case::nova_catalog(&NOVA, true, "", json!("TEXT_RETRIEVAL"))]
#[case::nova_startup_override(&NOVA, false, CLASSIFY, json!("CLASSIFICATION"))]
#[case::nova_catalog_override(&NOVA, true, CLASSIFY, json!("CLASSIFICATION"))]
#[case::nova_null(&NOVA, true, r#","embeddingPurpose":null"#, json!("TEXT_RETRIEVAL"))]
#[case::titan_request_format(&TITAN, false, r#","encoding_format":"float""#, json!(["binary"]))]
#[case::catalog_request_format(&TITAN, true, r#","encoding_format":"float","embeddingTypes":null"#, json!(["binary"]))]
#[case::titan_request_both(&TITAN, true, r#","encoding_format":"base64","embeddingTypes":["float"]"#, json!(["float"]))]
#[case::titan_request_types(&TITAN_FORMAT, true, r#","embeddingTypes":["binary"]"#, json!(["binary"]))]
#[case::titan_null_native(&TITAN_FORMAT, false, r#","embeddingTypes":null,"encoding_format":"base64""#, json!(["binary"]))]
#[case::titan_empty_list(&TITAN_FORMAT, true, r#","embeddingTypes":[],"encoding_format":"float""#, json!([]))]
#[case::async_titan(&ASYNC_TITAN, true, r#","encoding_format":"float""#, json!(["binary"]))]
#[tokio::test]
async fn bedrock_native_options(
    #[case] options: &NativeOptions,
    #[case] catalog: bool,
    #[case] overrides: &str,
    #[case] expected: JsonValue,
) {
    let stale = catalog.then_some(options.stale);
    let body = outbound_body(
        options.params,
        options.selected,
        stale,
        overrides,
        options.response,
    )
    .await;
    assert_eq!(body.pointer(options.path), Some(&expected));
    if options.path == TITAN.path {
        assert_eq!(body["inputText"], "hello");
        assert!(body.get("encoding_format").is_none());
        assert!(body.get("embedding_types").is_none());
    } else {
        let params = &body["singleEmbeddingParams"];
        assert_eq!(params["text"]["value"], "hello");
        assert_eq!(params["embeddingDimension"], 384_i32);
        assert!(body.get("embeddingPurpose").is_none());
    }
}

#[rstest]
#[case::request(
    "input_type: search_query",
    r#","encoding_format":"float","embeddingTypes":["binary"],"dimensions":1024,"embedding_dimension":256"#,
    "float",
    1_024_i32
)]
#[case::deployment(
    "encoding_format: float, dimensions: 1024, embeddingTypes: [binary], embedding_dimension: 256",
    "",
    "float",
    1_024_i32
)]
#[case::mixed(
    "embeddingTypes: [binary], embedding_dimension: 256",
    r#","encoding_format":"float","dimensions":1024"#,
    "float",
    1_024_i32
)]
#[case::all_request(
    "input_type: search_query",
    r#","encoding_format":"float","embeddingTypes":["binary"],"dimensions":1024,"embedding_dimension":256,"embedding_types":["int8"],"output_dimension":512"#,
    "int8",
    512_i32
)]
#[case::all_defaults(
    "encoding_format: float, dimensions: 1024, embeddingTypes: [binary], embedding_dimension: 256, embedding_types: [int8], output_dimension: 512",
    "",
    "int8",
    512_i32
)]
#[case::native_defaults(
    "embeddingTypes: [binary], embedding_dimension: 256, embedding_types: [int8], output_dimension: 512",
    r#","encoding_format":"float","dimensions":1024,"embedding_types":null,"output_dimension":null"#,
    "int8",
    512_i32
)]
#[case::native_request(
    "encoding_format: float, dimensions: 1024, embeddingTypes: [binary], embedding_dimension: 256, embedding_types: [binary], output_dimension: 256",
    r#","embedding_types":["int8"],"output_dimension":512"#,
    "int8",
    512_i32
)]
#[tokio::test]
async fn cohere_keeps_mapped_options_with_amazon_keys(
    #[case] options: &str,
    #[case] overrides: &str,
    #[case] kind: &str,
    #[case] size: i32,
) {
    let body = outbound_body(
        "model: 'bedrock/cohere.embed-v4:0', aws_region_name: eu-west-1",
        options,
        Some("dimensions: 256"),
        overrides,
        r#"{"embeddings":[[0.25,0.5]],"meta":{"billed_units":{"input_tokens":5}}}"#,
    )
    .await;
    assert_eq!(body["embedding_types"], JsonValue::from(vec![kind]));
    assert_eq!(body["output_dimension"], size);
    assert!(body.get("embeddingTypes").is_none());
    assert!(body.get("embedding_dimension").is_none());
}

#[rstest]
#[case::defaults("embeddingPurpose: null", "", 3072)]
#[case::output(
    "embeddingPurpose: null",
    r#","output_s3_uri":"s3://bucket/out""#,
    3072
)]
#[case::alias("embedding_dimension: 256", "", 256)]
#[case::both("dimensions: 1024, embedding_dimension: 256", "", 256)]
#[case::both_override(
    "dimensions: 1024, embedding_dimension: 256",
    r#","embedding_dimension":384"#,
    384
)]
#[case::dimensions("embeddingDimension: 384", r#","dimensions":1024"#, 1024)]
#[case::native("embeddingDimension: 384", r#","embeddingDimension":256"#, 256)]
#[case::request_dimensions("embedding_dimension: 256", r#","dimensions":1024"#, 256)]
#[case::request_alias("dimensions: 1024", r#","embedding_dimension":256"#, 256)]
#[case::request_both(
    "dimensions: 1024",
    r#","dimensions":384,"embedding_dimension":256"#,
    256
)]
#[case::null_request_alias(
    "dimensions: 1024",
    r#","dimensions":384,"embedding_dimension":null"#,
    384
)]
#[case::null_alias_with_default(
    "embedding_dimension: 256",
    r#","dimensions":1024,"embedding_dimension":null"#,
    256
)]
#[tokio::test]
async fn nova_plain_text_defaults(
    #[case] options: &str,
    #[case] overrides: &str,
    #[case] dimension: i64,
) {
    let body = outbound_body(
        NOVA.params,
        options,
        Some(NOVA.stale),
        overrides,
        NOVA.response,
    )
    .await;
    let params = &body["singleEmbeddingParams"];
    assert_eq!(params["embeddingPurpose"], "GENERIC_INDEX");
    assert_eq!(params["embeddingDimension"], dimension);
    assert!(params.get("dimensions").is_none());
    assert!(params.get("embedding_dimension").is_none());
    assert!(params.get("output_s3_uri").is_none());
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
        "- model_name: emb\n  litellm_params: {{model: 'bedrock/amazon.titan-embed-text-v2:0', dimensions: 256, normalize: false, encoding_format: float, api_base: http://{}, aws_region_name: eu-west-1, aws_access_key_id: route-access, aws_secret_access_key: route-secret}}",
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
    assert_eq!(options["normalize"], false);
    assert_eq!(options["embeddingTypes"], json!(["float"]));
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
#[case::hub("routed", "huggingface/org/embed", "      input_type: feature-extraction\n", json!(["hello"]))]
#[case::hub_alias(
    "public",
    "huggingface/org/embed",
    "      input_type: feature-extraction\nrouter_settings: {model_group_alias: {public: routed}}\n",
    json!(["hello"])
)]
#[case::openai("routed", "openai/text-embedding-3-small", "", json!([[15339]]))]
#[case::foundry("routed", "embed", "      custom_llm_provider: azure_ai\n", json!(["hello"]))]
#[tokio::test]
async fn token_lists_are_decoded_for_the_selected_adapter(
    #[case] requested: &str,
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
    let (app, _state, test) = routed_app(model, upstream.address, defaults).await;
    let body = format!(r#"{{"model":"{requested}","input":[[15339]]}}"#);
    let request = posted("/v1/embeddings", &body);
    let result = exchanged(app, request, upstream).await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.body);
    let calls = test.hooks.pre_call_data();
    let data = calls.first().unwrap().as_ref().unwrap();
    let hook_input = if requested == "routed" {
        input.clone()
    } else {
        json!([[15339]])
    };
    assert_eq!(data.get("input"), Some(&hook_input));
    let sent: JsonValue = serde_json::from_str(&result.sent).unwrap();
    let key = if model.starts_with("huggingface/") {
        "inputs"
    } else {
        "input"
    };
    assert_eq!(sent[key], input);
}

#[tokio::test]
async fn hooks_decode_tokens_for_the_current_catalog_backend() {
    let upstream = serve(reply("200 OK", &[], EMBEDDING_ANSWER), Duration::ZERO).unwrap();
    let address = upstream.address;
    let (app, state, test) = hooked_app("openai/text-embedding-3-small", address, "").await;
    let rows = format!(
        "- {{model_name: routed, litellm_params: {{model: embed, custom_llm_provider: azure_ai, api_key: own, api_base: http://{address}/v1}}}}"
    );
    let entries = serde_saphyr::from_str(&rows).unwrap();
    assert!(
        state
            .shared
            .router
            .install(router_over(&state.config, entries))
    );

    let body = r#"{"model":"routed","input":[[15339]]}"#;
    let request = posted("/v1/embeddings", body);
    let result = exchanged(app, request, upstream).await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.body);
    let calls = test.hooks.pre_call_data();
    let hook = calls.first().unwrap().as_ref().unwrap();
    assert_eq!(hook.get("input"), Some(&json!(["hello"])));
    let sent: JsonValue = serde_json::from_str(&result.sent).unwrap();
    assert_eq!(sent["input"], json!(["hello"]));
}

#[rstest]
#[case::startup(false, "", "configured-target", "START")]
#[case::catalog(true, "", "configured-target", "START")]
#[case::request_override(
    true,
    r#", "model_id":"request-target", "truncate":"END""#,
    "request-target",
    "END"
)]
#[tokio::test]
async fn bedrock_invocation_uses_selected_deployment_options(
    #[case] catalog: bool,
    #[case] overrides: &str,
    #[case] target: &str,
    #[case] truncate: &str,
) {
    let reply_body = r#"{"embeddings":[[0.25,0.5]],"meta":{"billed_units":{"input_tokens":5}}}"#;
    let upstream = serve(reply("200 OK", &[], reply_body), Duration::ZERO).unwrap();
    let rows = format!(
        "- {{model_name: emb, litellm_params: {{model: bedrock/cohere.embed-english-v3, api_base: http://{}, aws_region_name: eu-west-1, api_key: own, model_id: configured-target, truncate: START, output_dimension: 2, embedding_types: [float]}}}}",
        upstream.address
    );
    let state = if catalog {
        installed(&rows, &rows)
    } else {
        state_for(&config_for(&format!("model_list:\n{rows}")))
    };
    let request = format!(r#"{{"model":"emb","input":"hello"{overrides}}}"#);
    let _answer = post(adapters::routes(state), &request, StatusCode::OK).await;
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, format!("POST /model/{target}/invoke HTTP/1.1"));
    let body: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(body["truncate"], truncate);
    assert_eq!(body["output_dimension"], json!(2));
    assert_eq!(body["embedding_types"], json!(["float"]));
    assert_eq!(body["texts"], json!(["hello"]));
}
