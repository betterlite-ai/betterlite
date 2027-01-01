use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use rstest::rstest;
use tokio::task::JoinSet;

use super::{adapters, config_for, embedding_router, executor_for, post, state_for, state_in};
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::cache_settings_update::manager::CacheParams;
use crate::proxy_router::tests::router_over;
use crate::routes::chat::call_hooks::tests::{drain_tasks, json};
use crate::routes::embeddings::tests::router_logging_calls::routed_app;
use crate::state::ServerState;

const HUB: &str = "huggingface/org/embed";
const MARENGO: &str = "bedrock/twelvelabs.marengo-embed-3-0-v1:0";
const REGION: &str = "      aws_region_name: eu-west-1\n";
const IMAGE: &str = r#"{"model":"emb","input":"data:image/png;base64,AAAA"}"#;
const TITAN: &str = "bedrock/amazon.titan-embed-image-v1";
const TITAN_REPLY: &str = r#"{"embedding":[0.25],"inputTextTokenCount":2}"#;
const MARENGO_REPLY: &str = r#"{"data":[{"embedding":[0.5]}]}"#;

fn gateway(address: SocketAddr, model: &str) -> Router {
    let source = format!(
        "model_list:\n- model_name: emb\n  litellm_params: {{model: '{model}', api_key: own, api_base: http://{address}, aws_region_name: eu-west-1}}"
    );
    adapters::routes(state_for(&config_for(&source)))
}

async fn finish<Reply>(upstream: Serving<Reply>) -> Result<Reply, FixtureError>
where
    Reply: Send + 'static,
{
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || upstream.finish());
    tasks.join_next().await.unwrap().unwrap()
}

async fn answer(router: Router, body: &str) -> JsonValue {
    let bytes = post(router, body, StatusCode::OK).await;
    serde_json::from_slice(&bytes).unwrap()
}

#[rstest]
#[case::plain("similarity", "[0,-0.375]", [0,1])]
#[case::indexed("sentence-similarity", r#"{"similarities":[[9,0],[2,-0.375]]}"#, [9,2])]
#[case::wide("sentence-similarity", r#"{"similarities":[[4294967296,0],[4294967295,-0.375]]}"#, [0x0001_0000_0000,0xFFFF_FFFF])]
#[tokio::test]
async fn hub_returns_scores_in_provider_order(
    #[case] tag: &str,
    #[case] scores: &str,
    #[case] indices: [u64; 2],
) {
    let upstream = serve(reply("200 OK", &[], scores), Duration::ZERO).unwrap();
    let body = format!(r#"{{"model":"emb","input":["source","one","two"],"input_type":"{tag}"}}"#);
    let response = answer(gateway(upstream.address, HUB), &body).await;
    let sent: JsonValue = serde_json::from_str(&finish(upstream).await.unwrap().body).unwrap();
    assert_eq!(
        sent["inputs"],
        json!({"source_sentence":"source","sentences":["one","two"]})
    );
    assert_eq!(response["object"], "list");
    assert_eq!(response["model"], "emb");
    let [first, second] = indices;
    let expected = format!(
        r#"[{{"object":"embedding","index":{first},"embedding":0}},{{"object":"embedding","index":{second},"embedding":-0.375}}]"#
    );
    assert_eq!(
        response["data"],
        serde_json::from_str::<JsonValue>(&expected).unwrap()
    );
    assert_eq!(
        response["usage"].get("prompt_tokens_details"),
        Some(&JsonValue::Null)
    );
}

#[rstest]
#[case::similarity("similarity")]
#[case::sentence_similarity("sentence-similarity")]
#[tokio::test]
async fn similarity_requires_a_comparison(#[case] tag: &str) {
    let upstream = serve(reply("200 OK", &[], "[]"), Duration::ZERO).unwrap();
    let body = format!(r#"{{"model":"emb","input":["alone"],"input_type":"{tag}"}}"#);
    let bytes = post(
        gateway(upstream.address, HUB),
        &body,
        StatusCode::BAD_REQUEST,
    )
    .await;
    let response: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(response["error"]["type"], "invalid_request_error");
    assert_eq!(response["error"].get("param"), Some(&JsonValue::Null));
    assert_eq!(response["error"]["code"], "400");
    assert!(matches!(
        finish(upstream).await,
        Err(FixtureError::NoRequest)
    ));
}

#[rstest]
#[case::titan(TITAN, IMAGE, TITAN_REPLY, json!({"cached_tokens":null,"audio_tokens":null,"text_tokens":null,"image_tokens":null,"video_tokens":null,"image_count":1}), 2)]
#[case::no_images(TITAN, adapters::TEXT, TITAN_REPLY, JsonValue::Null, 2)]
#[case::nova("bedrock/amazon.nova-2-multimodal-embed-v1", IMAGE,
    r#"{"embeddings":[{"embedding":[1,2,3,4]}]}"#,
    json!({"cached_tokens":null,"audio_tokens":null,"text_tokens":null,"image_tokens":null,"video_tokens":null,"image_count":1}), 1)]
#[case::text(MARENGO, adapters::TEXT, MARENGO_REPLY, json!({"cached_tokens":null,"audio_tokens":null,"text_tokens":null,"image_tokens":null,"video_tokens":null,"query_count":1}), 0)]
#[case::image(MARENGO, r#"{"model":"emb","input":"AAAA","input_type":"image"}"#, MARENGO_REPLY,
    json!({"cached_tokens":null,"audio_tokens":null,"text_tokens":null,"image_tokens":null,"video_tokens":null,"image_count":1}), 0)]
#[case::text_image(MARENGO, r#"{"model":"emb","input":"caption","input_type":"text_image","media_source":"AAAA"}"#,
    MARENGO_REPLY, json!({"cached_tokens":null,"audio_tokens":null,"text_tokens":null,"image_tokens":null,"video_tokens":null,"image_count":1,"query_count":1}), 0)]
#[tokio::test]
async fn bedrock_preserves_billed_units(
    #[case] model: &str,
    #[case] request: &str,
    #[case] result: &str,
    #[case] details: JsonValue,
    #[case] tokens: u32,
) {
    let upstream = serve(reply("200 OK", &[], result), Duration::ZERO).unwrap();
    let response = answer(gateway(upstream.address, model), request).await;
    assert!(
        finish(upstream)
            .await
            .unwrap()
            .line
            .starts_with("POST /model/")
    );
    let usage = &response["usage"];
    assert_eq!(usage.get("prompt_tokens_details"), Some(&details));
    assert_eq!(usage["prompt_tokens"], tokens);
    assert_eq!(usage["total_tokens"], tokens);
    assert_eq!(usage["completion_tokens"], 0_u32);
}

#[tokio::test]
async fn marengo_counts_each_media_source_and_nonempty_query() {
    let upstream = serve_each(vec![reply("200 OK", &[], MARENGO_REPLY); 2]).unwrap();
    let request = r#"{"model":"emb","input":["caption",""],"input_type":"multi_input","media_sources":{"a":"AAAA","b":"BBBB"}}"#;
    let response = answer(gateway(upstream.address, MARENGO), request).await;
    assert_eq!(finish(upstream).await.unwrap().len(), 2);
    assert_eq!(response["data"].as_array().unwrap().len(), 2);
    let usage = &response["usage"];
    assert_eq!(usage["total_tokens"], 0_u32);
    assert_eq!(usage["prompt_tokens_details"]["query_count"], 1_u32);
    assert_eq!(usage["prompt_tokens_details"]["image_count"], 4_u32);
}

#[tokio::test]
async fn direct_reply_keeps_scores_and_counts() {
    let wire = r#"{"object":"list","model":"provider","data":[{"object":"embedding","index":18446744073709551615,"embedding":0.25}],
        "usage":{"prompt_tokens":0,"total_tokens":0,"prompt_tokens_details":{"image_count":2,"query_count":1}}}"#;
    let upstream = serve(reply("200 OK", &[], wire), Duration::ZERO).unwrap();
    let source = format!(
        "model_list:\n- model_name: emb\n  litellm_params: {{model: openai/embed, api_key: own, api_base: http://{}}}",
        upstream.address
    );
    let router = embedding_router(Arc::new(executor_for(&source)), None, None);
    let response = answer(router, adapters::TEXT).await;
    assert!(finish(upstream).await.unwrap().line.starts_with("POST "));
    assert_eq!(response["model"], "emb");
    assert_eq!(
        response["data"],
        json!([{"object":"embedding","index":u64::MAX,"embedding":0.25}])
    );
    assert_eq!(
        response["usage"]["prompt_tokens_details"],
        json!({"cached_tokens":null,"audio_tokens":null,"text_tokens":null,"image_tokens":null,"video_tokens":null,"query_count":1,"image_count":2})
    );
}

async fn cached_gateway(
    model: &str,
    address: SocketAddr,
    defaults: &str,
) -> (Router, Arc<ServerState>) {
    let (app, state, _hooks) = routed_app(model, address, defaults).await;
    open_cache(&state);
    (app, state)
}

fn open_cache(state: &ServerState) {
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    let prior = state.shared.cache_reinit.init_cache_usage(&params).unwrap();
    assert!(prior.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn marengo_hit_and_merge_keep_provider_usage_separate() {
    let upstream = serve_each(vec![reply("200 OK", &[], MARENGO_REPLY); 2]).unwrap();
    let (app, state) = cached_gateway(MARENGO, upstream.address, REGION).await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let request = r#"{"model":"routed","input":["first"],"caching":true,"input_type":"multi_input","media_sources":{"a":"AAAA","b":"BBBB"}}"#;
    let first = answer(app.clone(), request).await;
    state.shared.cache_writes.wait_idle().await;
    let both = request.replace(r#"["first"]"#, r#"["first","second"]"#);
    let merged = answer(app.clone(), &both).await;
    state.shared.cache_writes.wait_idle().await;
    let requests = finish(upstream).await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].body.contains("second"));
    assert!(!requests[1].body.contains("first"));
    let hit = answer(app, &both).await;
    drain_tasks(&state).await;
    assert_eq!(hit["usage"], merged["usage"]);
    assert_eq!(hit["data"], merged["data"]);
    assert_eq!(hit["data"].as_array().unwrap().len(), 2);
    assert_eq!(
        hit["usage"]["prompt_tokens_details"],
        json!({"cached_tokens":null,"audio_tokens":null,"text_tokens":null,"image_tokens":null,"video_tokens":null,"image_count":4,"query_count":2})
    );
    let logged = seen.logged();
    assert_eq!(logged.len(), 3);
    let fresh: Vec<JsonValue> = logged
        .iter()
        .filter(|event| event.cache_hit != Some(true))
        .map(|event| serde_json::to_value(&event.response).unwrap())
        .collect();
    assert_eq!(fresh.len(), 2);
    assert!(fresh.iter().all(|provider| {
        provider["usage"]["prompt_tokens_details"] == first["usage"]["prompt_tokens_details"]
            && provider["data"].as_array().unwrap().len() == 1
    }));
}

#[rstest]
#[case::omitted("feature-extraction", "", false)]
#[case::explicit_null("feature-extraction", r#","input_type":null"#, false)]
#[case::catalog("embed", "", true)]
#[case::catalog_null("feature-extraction", r#","input_type":null"#, true)]
#[case::catalog_environment("os.environ/EMBED_TASK", "", true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deployment_task_allows_cached_vectors(
    #[case] task: &str,
    #[case] supplied: &str,
    #[case] catalog: bool,
) {
    let upstream = serve(reply("200 OK", &[], "[[0.5]]"), Duration::ZERO).unwrap();
    let row = format!(
        "- model_name: emb\n  model_info: {{id: hub}}\n  litellm_params: {{model: {HUB}, input_type: {task}, api_key: own, api_base: http://{}}}",
        upstream.address
    );
    let state = if catalog {
        let startup = row.replace(&format!("input_type: {task}"), "input_type: similarity");
        let config = config_for(&format!("model_list:\n{startup}"));
        let env = BTreeMap::from([("EMBED_TASK".to_owned(), "feature-extraction".to_owned())]);
        let live = state_in(&config, env);
        let entries = serde_saphyr::from_str(&row).unwrap();
        assert!(live.shared.router.install(router_over(&config, entries)));
        live
    } else {
        state_for(&config_for(&format!("model_list:\n{row}")))
    };
    open_cache(&state);
    let app = adapters::routes(Arc::clone(&state));
    let body = format!(r#"{{"model":"emb","input":["target"],"caching":true{supplied}}}"#);
    let first = answer(app.clone(), &body).await;
    assert_eq!(first["data"][0]["embedding"], json!([0.5]));
    state.shared.cache_writes.wait_idle().await;
    let sent = finish(upstream).await.unwrap();
    let request: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(request["inputs"], json!(["target"]));
    let hit = answer(app, &body).await;
    assert_eq!(hit["data"], first["data"]);
    drain_tasks(&state).await;
}

#[rstest]
#[case::requested(
    "      input_type: feature-extraction\n",
    r#","input_type":"similarity""#
)]
#[case::configured("      input_type: sentence-similarity\n", "")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cached_vectors_cannot_remove_a_comparison_sentence(
    #[case] defaults: &str,
    #[case] tag: &str,
) {
    let upstream = serve_each(vec![
        reply("200 OK", &[], "[[0.5]]"),
        reply("200 OK", &[], "[0.25]"),
    ])
    .unwrap();
    let (app, state) = cached_gateway(HUB, upstream.address, defaults).await;
    compare_with_cached_target(app, &state, tag, upstream).await;
}

async fn compare_with_cached_target(
    app: Router,
    state: &ServerState,
    tag: &str,
    upstream: Serving<Vec<Request>>,
) {
    let independent =
        r#"{"model":"routed","input":["target"],"input_type":"feature-extraction","caching":true}"#;
    let vector = answer(app.clone(), independent).await;
    assert_eq!(vector["data"][0]["embedding"], json!([0.5]));
    state.shared.cache_writes.wait_idle().await;
    assert_eq!(
        answer(app.clone(), independent).await["data"],
        vector["data"]
    );
    let query = format!(r#"{{"model":"routed","input":["source","target"],"caching":true{tag}}}"#);
    let response = answer(app, &query).await;
    drain_tasks(state).await;
    assert_eq!(
        response["data"],
        json!([{"object":"embedding","index":0,"embedding":0.25}])
    );
    let requests = finish(upstream).await.unwrap();
    let compared: JsonValue = serde_json::from_str(&requests[1].body).unwrap();
    assert_eq!(
        compared["inputs"],
        json!({"source_sentence":"source","sentences":["target"]})
    );
}

#[rstest]
#[case::startup(false)]
#[case::catalog(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_ids_keep_the_selected_task(#[case] catalog: bool) {
    let upstream = serve_each(vec![
        reply("200 OK", &[], "[[0.5]]"),
        reply("200 OK", &[], "[0.25]"),
    ])
    .unwrap();
    let row = |name: &str, task: &str| {
        format!(
            "- model_name: {name}\n  model_info: {{id: shared}}\n  litellm_params: {{model: {HUB}, input_type: {task}, api_key: own, api_base: http://{}}}",
            upstream.address
        )
    };
    let vectors = row("other", "feature-extraction");
    let comparisons = row("routed", "similarity");
    let config = config_for(&format!("model_list:\n{vectors}\n{comparisons}"));
    let state = state_for(&config);
    if catalog {
        let entries = serde_saphyr::from_str(&format!("{comparisons}\n{vectors}")).unwrap();
        assert!(state.shared.router.install(router_over(&config, entries)));
    }
    open_cache(&state);
    let app = adapters::routes(Arc::clone(&state));
    compare_with_cached_target(app, &state, "", upstream).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sentence_transformers_compare_even_with_an_embed_tag() {
    let upstream = serve_each(vec![
        reply("200 OK", &[], "[[0.5],[0.25]]"),
        reply("200 OK", &[], "[0.125]"),
    ])
    .unwrap();
    let model = "huggingface/sentence-transformers/example";
    let (app, state) = cached_gateway(model, upstream.address, "").await;
    let request =
        r#"{"model":"routed","input":["first","target"],"input_type":"embed","caching":true}"#;
    let first = answer(app.clone(), request).await;
    assert_eq!(first["data"].as_array().unwrap().len(), 2);
    state.shared.cache_writes.wait_idle().await;
    let response = answer(app, &request.replace("first", "second")).await;
    drain_tasks(&state).await;
    assert_eq!(response["data"][0]["embedding"], json!(0.125));
    let requests = finish(upstream).await.unwrap();
    let compared: JsonValue = serde_json::from_str(&requests[1].body).unwrap();
    assert_eq!(
        compared["inputs"],
        json!({"source_sentence":"second","sentences":["target"]})
    );
}
