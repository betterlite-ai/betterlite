use std::{collections::BTreeMap, sync::Arc};

use axum::{Extension, Router, http::StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_http_fixture::{error::FixtureError, reply::reply, server::serve};
use betterlite_router::routing_state_store::test_support::FakeRedis;
use rstest::rstest;
use std::time::Duration;

use super::{
    EMBEDDING_ANSWER, ErrorEnvelope, HUB, MockEmbeddingReply, RESERVED, adapters, assert_mock,
    caller_through_key_stage, config_for, exchange, installed, litellm_text, post, recorder,
    with_refresh,
};
use crate::proxy_router::tests::router_over;
use crate::routes::tests::executor_and_shared;
use crate::routing::io_token_limits::Runtime;
use crate::state::ServerState;

const GLOBAL: &str = "- {model_name: 'emb-*', model_info: {id: global}, litellm_params: {model: 'huggingface/org/*', weight: 0, mock_response: [1]}}";
const PRIVATE: &str = "- {model_name: internal, model_info: {id: private, team_id: blue, team_public_model_name: served}, litellm_params: {model: huggingface/org/team, weight: 1, mock_response: [2]}}";
const RED: &str = r#"{"team_id":"red"}"#;
const ADMIN: &str = r#"{"user_role":"proxy_admin"}"#;
const SERVED: &str = r#"{"model":"served","input":"hello"}"#;
const DEFAULT_SPARE: &str = "router_settings: {fallbacks: [{'*': [spare]}]}";

fn catalog_state(startup: &str, rows: &str, settings: &str) -> Arc<ServerState> {
    let config = config_for(&format!("model_list:\n{startup}\n{settings}"));
    configured_catalog(&config, rows)
}

fn configured_catalog(config: &Config, rows: &str) -> Arc<ServerState> {
    let (chat, shared) = executor_and_shared(config, BTreeMap::new(), None);
    let entries = serde_saphyr::from_str(rows).unwrap();
    assert!(shared.router.install(router_over(config, entries)));
    Arc::new(ServerState::new(config, Arc::new(chat), Arc::new(shared)))
}

fn catalog_app(rows: &str, settings: &str, auth: &str) -> Router {
    let state = catalog_state(rows, rows, settings);
    adapters::routes(state).layer(Extension(caller_through_key_stage(auth)))
}

#[rstest]
#[case::other_team(RED)]
#[case::teamless("{}")]
#[tokio::test]
async fn routing_group_excludes_other_teams(#[case] auth: &str) {
    let global = GLOBAL
        .replace("emb-*", "regular")
        .replace("org/*", "org/global");
    let rows = format!("{global}\n{PRIVATE}");
    let settings = "router_settings:\n  routing_groups:\n  - {group_name: group, models: [regular, internal], routing_strategy: simple-shuffle}";
    let app = catalog_app(&rows, settings, auth);
    assert_mock(
        app,
        r#"{"model":"group","input":"hello"}"#,
        "global",
        &[1.0_f64],
    )
    .await;
}

#[tokio::test]
async fn promoted_openai_standby_drops_its_startup_mock() {
    let upstream = serve(reply("200 OK", &[], EMBEDDING_ANSWER), Duration::ZERO).unwrap();
    let startup = format!(
        "- model_name: emb
  model_info: {{id: standby}}
  litellm_params: {{model: openai/embed, api_base: http://{}/v1, api_key: own, weight: 0, mock_response: [9]}}",
        upstream.address
    );
    let live = startup.replace("weight: 0, mock_response: [9]", "weight: 1");
    let app = adapters::routes(installed(&startup, &live));
    let body = post(app, adapters::TEXT, StatusCode::OK).await;
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /v1/embeddings HTTP/1.1"
    );
    let result: MockEmbeddingReply = serde_json::from_slice(&body).unwrap();
    assert_eq!(result.data[0].embedding, [0.1_f64]);
}

async fn assert_exhausted(live: &str, settings: &str, retry_after: Option<&str>) {
    let startup =
        "- {model_name: emb, litellm_params: {model: openai/embedding, mock_response: [1]}}";
    let state = catalog_state(startup, live, settings);
    let (port, asked) = recorder(true);
    let app = with_refresh(state, port).layer(Extension(caller_through_key_stage("{}")));
    let (headers, answer) = exchange(app, adapters::TEXT, StatusCode::TOO_MANY_REQUESTS).await;
    assert!(asked().is_empty());
    assert_eq!(
        headers
            .get("retry-after")
            .map(|value| value.to_str().unwrap()),
        retry_after
    );
    let envelope: JsonValue = serde_json::from_slice(&answer).unwrap();
    assert_eq!(envelope["error"]["type"], "rate_limit_error");
    assert_eq!(envelope["error"].get("param"), Some(&JsonValue::Null));
    assert_eq!(envelope["error"]["code"], "429");
}

#[tokio::test]
async fn screened_pool_cannot_reuse_startup_mock() {
    let live = PRIVATE.replace("model_name: internal", "model_name: emb");
    assert_exhausted(&live, "", Some("5")).await;
    assert_exhausted(&live, "router_settings: {cooldown_time: 7.25}", Some("8")).await;
    assert_exhausted(&live, "router_settings: {cooldown_time: 0}", None).await;
}

#[rstest]
#[case::reserved(RESERVED)]
#[case::paused("blocked: true")]
#[tokio::test]
async fn unavailable_public_and_active_private_exhaust_the_pool(#[case] condition: &str) {
    let private = PRIVATE.replace("model_name: internal", "model_name: emb");
    let public = format!(
        "- {{model_name: emb, model_info: {{id: public, {condition}}}, litellm_params: {{{HUB}}}}}"
    );
    assert_exhausted(&format!("{public}\n{private}"), "", Some("5")).await;
}

#[tokio::test]
async fn exhausted_pool_reports_the_cached_cooldown_and_type() {
    let rows = PRIVATE.replace("model_name: internal", "model_name: emb");
    let state = catalog_state(&rows, &rows, "");
    let runtime = state.token_limits.as_ref().unwrap();
    runtime
        .cooldowns
        .cooldowns
        .add("private", "busy", 429, Some(37.0_f64))
        .await
        .unwrap();
    let app = adapters::routes(state).layer(Extension(caller_through_key_stage("{}")));
    let (headers, answer) = exchange(app, adapters::TEXT, StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(headers["retry-after"], "37");
    let envelope: JsonValue = serde_json::from_slice(&answer).unwrap();
    assert_eq!(envelope["error"]["type"], "all_deployments_in_cooldown");
}

#[tokio::test]
async fn virtual_group_exhaustion_uses_the_group_name_for_cooldowns() {
    let settings = "router_settings:\n  routing_groups:\n  - {group_name: emb, models: [internal], routing_strategy: simple-shuffle}";
    let state = catalog_state(PRIVATE, PRIVATE, settings);
    let runtime = state.token_limits.as_ref().unwrap();
    runtime
        .cooldowns
        .cooldowns
        .add("private", "busy", 429, Some(37.0_f64))
        .await
        .unwrap();
    let app = adapters::routes(state).layer(Extension(caller_through_key_stage("{}")));
    let (headers, answer) = exchange(app, adapters::TEXT, StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(headers["retry-after"], "5");
    let envelope: JsonValue = serde_json::from_slice(&answer).unwrap();
    assert_eq!(envelope["error"]["type"], "rate_limit_error");
}

async fn cooldown_replicas(rows: &str, interval: f64) -> (Arc<ServerState>, Runtime, FakeRedis) {
    let redis = FakeRedis::try_start().await.unwrap();
    let startup = PRIVATE.replace("model_name: internal", "model_name: emb");
    let mut config = config_for(&format!(
        "model_list:\n{startup}\nrouter_settings: {{redis_host: 127.0.0.1, redis_port: {}}}",
        redis.port()
    ));
    config.sections.cooldown_state.read_interval_seconds = interval;
    let state = configured_catalog(&config, rows);
    let writer = Runtime::new(&config, Arc::clone(&state.shared.router)).unwrap();
    (state, writer, redis)
}

async fn write_cooldowns(writer: &Runtime, ids: &[String], seconds: f64) {
    for id in ids {
        writer
            .cooldowns
            .cooldowns
            .add(id, "busy", 429, Some(seconds))
            .await
            .unwrap();
    }
}

async fn assert_cooldown(app: Router, delay: &str, kind: &str) {
    let (headers, answer) = exchange(app, adapters::TEXT, StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(headers["retry-after"], delay);
    let envelope: JsonValue = serde_json::from_slice(&answer).unwrap();
    assert_eq!(envelope["error"]["type"], kind);
}

#[tokio::test]
async fn exhaustion_reads_the_cooldown_written_by_another_replica() {
    let rows = PRIVATE.replace("model_name: internal", "model_name: emb");
    let other = PRIVATE.replace("id: private", &format!("id: {}", "x".repeat(1024)));
    let (state, writer, _redis) = cooldown_replicas(&format!("{rows}\n{other}"), 1.0_f64).await;
    let ids = [String::from("private")];
    write_cooldowns(&writer, &ids, 37.0_f64).await;
    let reader = &state.token_limits.as_ref().unwrap().cooldowns;
    assert!(reader.local_cooling_ids(&ids).unwrap().is_empty());
    let app = adapters::routes(Arc::clone(&state)).layer(Extension(caller_through_key_stage("{}")));
    assert_cooldown(app, "37", "all_deployments_in_cooldown").await;
    assert_eq!(reader.local_cooling_ids(&ids).unwrap(), ids);
}

#[rstest]
#[case::throttled(60.0_f64, "5", "rate_limit_error")]
#[case::immediate(0.0_f64, "37", "all_deployments_in_cooldown")]
#[tokio::test]
async fn remote_write_after_a_miss_observes_the_read_interval(
    #[case] interval: f64,
    #[case] delay: &str,
    #[case] kind: &str,
) {
    let rows = PRIVATE.replace("model_name: internal", "model_name: emb");
    let (state, writer, _redis) = cooldown_replicas(&rows, interval).await;
    let app = adapters::routes(state).layer(Extension(caller_through_key_stage("{}")));
    assert_cooldown(app.clone(), "5", "rate_limit_error").await;
    write_cooldowns(&writer, &[String::from("private")], 37.0_f64).await;
    assert_cooldown(app, delay, kind).await;
}

#[tokio::test]
async fn remote_overwrite_preserves_the_active_cached_cooldown() {
    let rows = PRIVATE.replace("model_name: internal", "model_name: emb");
    let (state, writer, _redis) = cooldown_replicas(&rows, 0.0_f64).await;
    let app = adapters::routes(state).layer(Extension(caller_through_key_stage("{}")));
    let ids = [String::from("private")];
    write_cooldowns(&writer, &ids, 37.0_f64).await;
    assert_cooldown(app.clone(), "37", "all_deployments_in_cooldown").await;
    write_cooldowns(&writer, &ids, 11.0_f64).await;
    assert_cooldown(app, "37", "all_deployments_in_cooldown").await;
}

#[tokio::test]
async fn shared_cooldowns_outlive_local_cache_capacity() {
    let mut ids: Vec<_> = (0_u16..200).map(|index| format!("z{index}")).collect();
    let mut rows: Vec<_> = ids
        .iter()
        .map(|id| {
            format!("- {{model_name: other, model_info: {{id: {id}}}, litellm_params: {{{HUB}}}}}")
        })
        .collect();
    ids.push(String::from("a"));
    rows.push(
        PRIVATE
            .replace("model_name: internal", "model_name: emb")
            .replace("id: private", "id: a"),
    );
    let (state, writer, _redis) = cooldown_replicas(&rows.join("\n"), 1.0_f64).await;
    write_cooldowns(&writer, &ids, 37.0_f64).await;
    let app = adapters::routes(state).layer(Extension(caller_through_key_stage("{}")));
    assert_cooldown(app.clone(), "37", "all_deployments_in_cooldown").await;
    assert_cooldown(app, "37", "all_deployments_in_cooldown").await;
}

#[tokio::test]
async fn exhaustion_uses_only_the_named_groups_shortest_cooldown() {
    let first = PRIVATE.replace("model_name: internal", "model_name: emb");
    let second = first.replace("id: private", "id: second");
    let other = PRIVATE.replace("id: private", "id: other");
    let oversized = PRIVATE.replace("id: private", &format!("id: {}", "x".repeat(1024)));
    let rows = format!("{first}\n{second}\n{other}\n{oversized}");
    let state = catalog_state(&first, &rows, "");
    let cache = &state.token_limits.as_ref().unwrap().cooldowns.cooldowns;
    cache
        .add("private", "busy", 429, Some(37.0_f64))
        .await
        .unwrap();
    cache
        .add("second", "busy", 429, Some(29.0_f64))
        .await
        .unwrap();
    cache
        .add("other", "busy", 429, Some(11.0_f64))
        .await
        .unwrap();
    let app = adapters::routes(state).layer(Extension(caller_through_key_stage("{}")));
    let (headers, answer) = exchange(app, adapters::TEXT, StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(headers["retry-after"], "29");
    let envelope: JsonValue = serde_json::from_slice(&answer).unwrap();
    assert_eq!(envelope["error"]["type"], "all_deployments_in_cooldown");
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(message.contains("other"), "{message}");
}

#[rstest]
#[case::reservation(ADMIN, RESERVED)]
#[case::grant(
    r#"{"user_role":"proxy_admin","models":["allowed"]}"#,
    "access_groups: [other]"
)]
#[tokio::test]
async fn admin_checks_ambiguity_after_pool_restrictions(
    #[case] auth: &str,
    #[case] condition: &str,
) {
    let rows = format!(
        "- {{model_name: emb, model_info: {{id: first, team_id: red, {condition}}}, litellm_params: {{{HUB}}}}}
- {{model_name: emb, model_info: {{id: second, team_id: blue, access_groups: [allowed]}}, litellm_params: {{model: huggingface/org/team, mock_response: [2]}}}}"
    );
    let app = catalog_app(&rows, "", auth);
    assert_mock(app, adapters::TEXT, "second", &[2.0_f64]).await;
}

#[tokio::test]
async fn teamless_caller_only_reaches_public_embeddings_in_a_mixed_pool() {
    let rows = "- {model_name: emb, model_info: {id: public}, litellm_params: {model: openai/embed, weight: 0, mock_response: [1]}}
- {model_name: emb, model_info: {id: private, team_id: blue}, litellm_params: {model: openai/embed, weight: 1, mock_response: [2]}}
- {model_name: emb, model_info: {id: hub, team_id: blue}, litellm_params: {model: huggingface/org/embed, weight: 0, mock_response: [3]}}";
    let app = catalog_app(rows, "", "{}");
    assert_mock(app, adapters::TEXT, "public", &[1.0_f64]).await;
}

#[tokio::test]
async fn team_screening_keeps_the_weights_of_the_remaining_public_rows() {
    let rows = "- {model_name: emb, model_info: {id: first}, litellm_params: {model: huggingface/org/a, weight: 0, mock_response: [1]}}
- {model_name: emb, model_info: {id: private, team_id: blue}, litellm_params: {model: huggingface/org/b, weight: 1, mock_response: [2]}}
- {model_name: emb, model_info: {id: last}, litellm_params: {model: huggingface/org/c, weight: 1, mock_response: [3]}}";
    let app = catalog_app(rows, "", "{}");
    assert_mock(app, adapters::TEXT, "last", &[3.0_f64]).await;
}

#[tokio::test]
async fn routing_group_resolves_a_members_team_public_name() {
    let global = GLOBAL
        .replace("emb-*", "served")
        .replace("org/*", "org/global")
        .replace("weight: 0", "weight: 1");
    let local = PRIVATE
        .replace("blue", "red")
        .replace("weight: 1", "weight: 0");
    let rows = format!("{global}\n{local}");
    let settings = "router_settings:\n  routing_groups:\n  - {group_name: group, models: [served], routing_strategy: simple-shuffle}";
    let app = catalog_app(&rows, settings, RED);
    assert_mock(
        app,
        r#"{"model":"group","input":"hello"}"#,
        "private",
        &[2.0_f64],
    )
    .await;
}

#[tokio::test]
async fn priority_uses_the_team_public_member_name() {
    let local = PRIVATE
        .replace("blue", "red")
        .replace("weight: 1", "weight: 0");
    let spare = GLOBAL
        .replace("emb-*", "spare")
        .replace("org/*", "org/spare")
        .replace("weight: 0", "weight: 1");
    let rows = format!("{local}\n{spare}");
    let settings = "router_settings:\n  routing_groups:\n  - {group_name: group, models: [served, spare], routing_strategy: priority, model_priorities: {served: 1, spare: 2}}";
    let app = catalog_app(&rows, settings, RED);
    assert_mock(
        app,
        r#"{"model":"group","input":"hello"}"#,
        "private",
        &[2.0_f64],
    )
    .await;
}

#[rstest]
#[case::global(GLOBAL)]
#[case::team(&PRIVATE.replace("blue", "red").replace("served", "emb-*"))]
#[tokio::test]
async fn wildcard_matches_do_not_dispatch_embeddings(#[case] rows: &str) {
    let app = catalog_app(rows, "", RED);
    let request = r#"{"model":"emb-item","input":"hello"}"#;
    let answer = post(app, request, StatusCode::BAD_REQUEST).await;
    let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(reply.error.message, litellm_text("emb-item"));
}

#[tokio::test]
async fn registered_team_pattern_name_uses_its_literal_deployment() {
    let rows = PRIVATE.replace("blue", "red").replace("served", "emb-*");
    let app = catalog_app(&rows, "", RED);
    let request = SERVED.replace("served", "emb-*");
    assert_mock(app, &request, "private", &[2.0_f64]).await;
}

#[tokio::test]
async fn inferred_embedding_wildcard_does_not_dispatch_or_fall_back() {
    let rows = "- {model_name: 'bedrock/*', model_info: {id: titan}, litellm_params: {model: 'bedrock/amazon.titan-embed-text-v2:0', mock_response: [1]}}
- {model_name: spare, model_info: {id: spare}, litellm_params: {model: huggingface/org/embed, mock_response: [2]}}";
    let app = catalog_app(rows, DEFAULT_SPARE, RED);
    let request = r#"{"model":"amazon.titan-embed-text-v2:0","input":"hello"}"#;
    let _answer = post(app, request, StatusCode::BAD_REQUEST).await;
}

#[rstest]
#[case::teamless("{}", GLOBAL, false)]
#[case::other_team(RED, GLOBAL, false)]
#[case::viewer(r#"{"user_role":"proxy_admin_viewer"}"#, GLOBAL, false)]
#[case::paused("{}", &GLOBAL.replace("id: global", "id: global, blocked: true"), false)]
#[case::owner(r#"{"team_id":"blue"}"#, GLOBAL, true)]
#[case::admin(ADMIN, GLOBAL, true)]
#[tokio::test]
async fn private_id_matching_a_wildcard_requires_authorization(
    #[case] auth: &str,
    #[case] wildcard: &str,
    #[case] authorized: bool,
) {
    let private = PRIVATE.replace("id: private", "id: emb-private");
    let app = catalog_app(&format!("{wildcard}\n{private}"), "", auth);
    let request = r#"{"model":"emb-private","input":"hello"}"#;
    if authorized {
        assert_mock(app, request, "emb-private", &[2.0_f64]).await;
        return;
    }
    let answer = post(app, request, StatusCode::BAD_REQUEST).await;
    let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(reply.error.message, litellm_text("emb-private"));
    assert_eq!(reply.error.error_type, "invalid_request_error");
    assert_eq!(reply.error.param, None);
    assert_eq!(reply.error.code, "400");
}

#[tokio::test]
async fn registered_embedding_name_precedes_a_matching_id() {
    let rows = "- {model_name: emb, model_info: {id: named}, litellm_params: {model: huggingface/org/named, mock_response: [1]}}
- {model_name: other, model_info: {id: emb}, litellm_params: {model: huggingface/org/pinned, mock_response: [2]}}";
    let app = catalog_app(rows, "", RED);
    assert_mock(app, adapters::TEXT, "named", &[1.0_f64]).await;
}

#[rstest]
#[case::unknown("", StatusCode::BAD_REQUEST)]
#[case::admitted(GLOBAL, StatusCode::OK)]
#[tokio::test]
async fn missing_embedding_group_requires_proxy_admission(
    #[case] wildcard: &str,
    #[case] status: StatusCode,
) {
    let upstream = serve(reply("200 OK", &[], "[[0.25,0.5]]"), Duration::ZERO).unwrap();
    let rows = format!(
        "- {{model_name: spare, model_info: {{id: hub}}, litellm_params: {{model: huggingface/org/embed, api_base: http://{}, input_type: feature-extraction}}}}\n{wildcard}",
        upstream.address
    );
    let app = catalog_app(&rows, DEFAULT_SPARE, RED);
    let request = r#"{"model":"different","input":"hello"}"#;
    let answer = post(app, request, status).await;
    if wildcard.is_empty() {
        let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
        assert_eq!(reply.error.message, litellm_text("different"));
        assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
    } else {
        assert_eq!(upstream.finish().unwrap().line, "POST / HTTP/1.1");
    }
}

#[rstest]
#[case::ordinary("{}")]
#[case::viewer(r#"{"user_role":"proxy_admin_viewer"}"#)]
#[case::other_team(RED)]
#[tokio::test]
async fn team_public_names_are_scoped(#[case] auth: &str) {
    let app = catalog_app(PRIVATE, "", auth);
    let _answer = post(app, SERVED, StatusCode::BAD_REQUEST).await;
}

#[rstest]
#[case::active("")]
#[case::blocked(", blocked: true")]
#[case::reserved(&format!(", blocked: true, {RESERVED}"))]
#[tokio::test]
async fn another_team_cannot_select_an_embedding_id(#[case] info: &str) {
    let rows = PRIVATE.replace("id: private", &format!("id: private{info}"));
    let app = catalog_app(&rows, "", RED);
    let request = SERVED.replace("served", "private");
    let answer = post(app, &request, StatusCode::BAD_REQUEST).await;
    let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(reply.error.message, litellm_text("private"));
}

#[tokio::test]
async fn proxy_admin_resolves_only_unambiguous_team_public_names() {
    let unique = catalog_app(PRIVATE, "", ADMIN);
    assert_mock(unique, SERVED, "private", &[2.0_f64]).await;
    let other = PRIVATE
        .replace("blue", "red")
        .replace("internal", "other")
        .replace("[2]", "[3]")
        .replace("id: private", "id: other");
    let rows = format!("{PRIVATE}\n{other}");
    let state = installed(&rows, &rows);
    let routes = adapters::routes(state);
    let admin = routes
        .clone()
        .layer(Extension(caller_through_key_stage(ADMIN)));
    let answer = post(admin.clone(), SERVED, StatusCode::BAD_REQUEST).await;
    let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(reply.error.error_type, "invalid_request_error");
    assert_eq!(reply.error.param, None);
    assert_eq!(reply.error.code, "400");
    assert!(
        reply
            .error
            .message
            .contains("matches deployments from multiple teams")
    );
    let request = SERVED.replace("served", "private");
    assert_mock(admin, &request, "private", &[2.0_f64]).await;
    let ordinary = routes.layer(Extension(caller_through_key_stage("{}")));
    let denied = post(ordinary, &request, StatusCode::BAD_REQUEST).await;
    let error: ErrorEnvelope = serde_json::from_slice(&denied).unwrap();
    assert_eq!(error.error.message, litellm_text("private"));
}

#[tokio::test]
async fn reserved_id_precedes_pause() {
    let info = format!("id: pinned, team_id: red, blocked: true, {RESERVED}");
    let spare = format!("id: spare, blocked: true, {RESERVED}");
    let mut state = adapters::paired([HUB; 2], [&info, &spare]);
    Arc::get_mut(&mut state.executor).unwrap().clock = || 43_200;
    let app = adapters::routes(Arc::new(state)).layer(Extension(caller_through_key_stage(RED)));
    let request = SERVED.replace("served", "pinned");
    let answer = post(app.clone(), &request, StatusCode::BAD_REQUEST).await;
    let envelope: JsonValue = serde_json::from_slice(&answer).unwrap();
    let error = &envelope["error"];
    assert_eq!(
        error["message"],
        "Deployment huggingface/a/b is reserved for another team until 00:00 UTC"
    );
    assert_eq!(error["type"], "invalid_request_error");
    assert_eq!(error.get("param"), Some(&JsonValue::Null));
    assert_eq!(error["code"], "400");
    let _blocked = post(app, adapters::TEXT, StatusCode::FORBIDDEN).await;
}

#[tokio::test]
async fn reserved_id_admits_its_team() {
    let rows = PRIVATE.replace("id: private", &format!("id: private, {RESERVED}"));
    let app = catalog_app(&rows, "", r#"{"team_id":"blue"}"#);
    let request = SERVED.replace("served", "private");
    assert_mock(app, &request, "private", &[2.0_f64]).await;
}

#[tokio::test]
async fn blocked_embedding_id_returns_service_unavailable() {
    let pinned = "- {model_name: regular, model_info: {id: emb-pinned, blocked: true}, litellm_params: {model: huggingface/org/pinned, mock_response: [2]}}";
    let app = catalog_app(pinned, "", RED);
    let status = StatusCode::SERVICE_UNAVAILABLE;
    let answer = post(app, r#"{"model":"emb-pinned","input":"hello"}"#, status).await;
    let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(reply.error.error_type, "internal_server_error");
    assert_eq!(reply.error.param, None);
    assert_eq!(reply.error.code, status.as_str());
}
