use std::{collections::BTreeMap, sync::Arc};

use axum::{Extension, Router, http::StatusCode};
use betterlite_http_fixture::{error::FixtureError, reply::reply, server::serve};
use rstest::rstest;
use std::time::Duration;

use super::{
    EMBEDDING_ANSWER, ErrorEnvelope, MockEmbeddingReply, adapters, assert_mock,
    caller_through_key_stage, config_for, exchange, installed, litellm_text, post,
};
use crate::proxy_router::tests::router_over;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;

const GLOBAL: &str = "- {model_name: 'emb-*', model_info: {id: global}, litellm_params: {model: 'huggingface/org/*', weight: 0, mock_response: [1]}}";
const PRIVATE: &str = "- {model_name: internal, model_info: {id: private, team_id: blue, team_public_model_name: served}, litellm_params: {model: huggingface/org/team, weight: 1, mock_response: [2]}}";
const RED: &str = r#"{"team_id":"red"}"#;
const ADMIN: &str = r#"{"user_role":"proxy_admin"}"#;
const SERVED: &str = r#"{"model":"served","input":"hello"}"#;

fn catalog_app(rows: &str, settings: &str, auth: &str) -> Router {
    let config = config_for(&format!("model_list:\n{rows}\n{settings}"));
    let (chat, shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let entries = serde_saphyr::from_str(rows).unwrap();
    assert!(shared.router.install(router_over(&config, entries)));
    let state = Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(shared)));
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
        &[1.0],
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

#[tokio::test]
async fn screened_pool_cannot_reuse_startup_mock() {
    let startup =
        "- {model_name: emb, litellm_params: {model: openai/embedding, mock_response: [1]}}";
    let live = PRIVATE.replace("model_name: internal", "model_name: emb");
    let app = adapters::routes(installed(startup, &live))
        .layer(Extension(caller_through_key_stage("{}")));
    let answer = post(app, adapters::TEXT, StatusCode::BAD_REQUEST).await;
    let envelope: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(envelope.error.message, litellm_text("emb"));
}

#[tokio::test]
async fn teamless_caller_only_reaches_public_embeddings_in_a_mixed_pool() {
    let rows = "- {model_name: emb, model_info: {id: public}, litellm_params: {model: openai/embed, weight: 0, mock_response: [1]}}
- {model_name: emb, model_info: {id: private, team_id: blue}, litellm_params: {model: openai/embed, weight: 1, mock_response: [2]}}
- {model_name: emb, model_info: {id: hub, team_id: blue}, litellm_params: {model: huggingface/org/embed, weight: 0, mock_response: [3]}}";
    let app = catalog_app(rows, "", "{}");
    assert_mock(app, adapters::TEXT, "public", &[1.0]).await;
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
        &[2.0],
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
        &[2.0],
    )
    .await;
}

#[rstest]
#[case::organization("emb-*", "huggingface/*", "emb-org/embed")]
#[case::empty("emb*", "huggingface/org/embed*", "emb")]
#[tokio::test]
async fn wildcard_preserves_huggingface_model(
    #[case] group: &str,
    #[case] model: &str,
    #[case] requested: &str,
) {
    let rows = format!(
        "- {{model_name: '{group}', litellm_params: {{model: '{model}', mock_response: [1]}}}}"
    );
    let request = format!(r#"{{"model":"{requested}","input":"hello"}}"#);
    let (headers, _) = exchange(catalog_app(&rows, "", RED), &request, StatusCode::OK).await;
    assert_eq!(headers["x-litellm-model-name"], "huggingface/org/embed");
}

const LOCAL_HOST: &str =
    "general_settings: {provider_url_destination_allowed_hosts: ['127.0.0.1']}";

#[rstest]
#[case::template("http://HOST/models/*", "item")]
#[case::base("*", "http://HOST/models/item")]
#[tokio::test]
async fn allowed_model_url_precedes_api_base(#[case] pattern: &str, #[case] capture: &str) {
    let upstream = serve(reply("200 OK", &[], "[[0.25,0.5]]"), Duration::ZERO).unwrap();
    let host = upstream.address.to_string();
    let model = pattern.replace("HOST", &host);
    let rows = format!(
        "- {{model_name: 'emb-*', litellm_params: {{model: 'huggingface/{model}', api_base: 'http://{host}/fallback', input_type: feature-extraction}}}}"
    );
    let name = capture.replace("HOST", &host);
    let request = format!(r#"{{"model":"emb-{name}","input":"hello"}}"#);
    let app = catalog_app(&rows, LOCAL_HOST, RED);
    let _answer = post(app, &request, StatusCode::OK).await;
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /models/item HTTP/1.1"
    );
}

#[rstest]
#[case::full_url("huggingface/*", "emb-http://")]
#[case::authority("huggingface/http://*", "emb-")]
#[tokio::test]
async fn wildcard_model_cannot_replace_the_configured_origin(
    #[case] model: &str,
    #[case] prefix: &str,
) {
    let response = reply("200 OK", &[], "[[0.25,0.5]]");
    let configured = serve(response.clone(), Duration::ZERO).unwrap();
    let other = serve(response, Duration::ZERO).unwrap();
    let rows = format!(
        "- {{model_name: 'emb-*', litellm_params: {{model: '{model}', api_base: 'http://{}/embed?v=1', input_type: feature-extraction}}}}",
        configured.address
    );
    let request = format!(
        r#"{{"model":"{prefix}{}/other","input":"hello"}}"#,
        other.address
    );
    let app = catalog_app(&rows, LOCAL_HOST, RED);
    let _answer = post(app, &request, StatusCode::BAD_REQUEST).await;
    assert!(matches!(configured.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(other.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::denied("", "127.0.0.1", "*", "item?next=1", StatusCode::BAD_REQUEST)]
#[case::allowed(LOCAL_HOST, "127.0.0.1", "*", "item?next=1", StatusCode::OK)]
#[case::variable_host(LOCAL_HOST, "*", "item", "127.0.0.1", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn expanded_model_url_requires_an_allowed_host(
    #[case] settings: &str,
    #[case] host: &str,
    #[case] path: &str,
    #[case] capture: &str,
    #[case] status: StatusCode,
) {
    let upstream = serve(reply("200 OK", &[], "[[0.25,0.5]]"), Duration::ZERO).unwrap();
    let rows = format!(
        "- {{model_name: 'emb-*', litellm_params: {{model: 'huggingface/http://{host}:{}/models/{path}', input_type: feature-extraction}}}}",
        upstream.address.port()
    );
    let request = format!(r#"{{"model":"emb-{capture}","input":"hello"}}"#);
    let _answer = post(catalog_app(&rows, settings, RED), &request, status).await;
    if status == StatusCode::OK {
        assert_eq!(
            upstream.finish().unwrap().line,
            "POST /models/item?next=1 HTTP/1.1"
        );
    } else {
        assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
    }
}

#[tokio::test]
async fn bedrock_encodes_the_wildcard_model_once() {
    let result = r#"{"embedding":[0.25,0.5],"inputTextTokenCount":3}"#;
    let upstream = serve(reply("200 OK", &[], result), Duration::ZERO).unwrap();
    let rows = format!(
        "- {{model_name: 'emb-*', litellm_params: {{model: 'bedrock/*', api_base: http://{}, aws_region_name: eu-west-1, api_key: own}}}}",
        upstream.address
    );
    let request = r#"{"model":"emb-amazon.titan-embed-text-v2:0","input":"hello"}"#;
    let _answer = post(catalog_app(&rows, "", RED), request, StatusCode::OK).await;
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /model/amazon.titan-embed-text-v2%3A0/invoke HTTP/1.1"
    );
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
        assert_mock(app, request, "emb-private", &[2.0]).await;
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
async fn explicit_embedding_id_precedes_a_wildcard() {
    let pinned = "- {model_name: regular, model_info: {id: emb-pinned}, litellm_params: {model: huggingface/org/pinned, mock_response: [2]}}";
    let rows = format!("{GLOBAL}\n{pinned}");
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

#[rstest]
#[case::overlap(true, "global", &[1.0])]
#[case::team_only(false, "private", &[2.0])]
#[tokio::test]
async fn global_pattern_precedes_the_team_pattern(
    #[case] overlap: bool,
    #[case] selected: &str,
    #[case] vector: &[f64],
) {
    let team = PRIVATE.replace("blue", "red").replace("served", "emb-*");
    let rows = if overlap {
        format!("{GLOBAL}\n{team}")
    } else {
        team
    };
    let app = catalog_app(&rows, "", RED);
    assert_mock(
        app,
        r#"{"model":"emb-query","input":"hello"}"#,
        selected,
        vector,
    )
    .await;
}

#[tokio::test]
async fn inferred_provider_reaches_its_embedding_wildcard() {
    let rows = "- {model_name: 'bedrock/*', model_info: {id: titan}, litellm_params: {model: 'bedrock/amazon.titan-embed-text-v2:0', mock_response: [1]}}";
    let app = catalog_app(rows, "", RED);
    let request = r#"{"model":"amazon.titan-embed-text-v2:0","input":"hello"}"#;
    assert_mock(app, request, "titan", &[1.0]).await;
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
    let settings = "router_settings: {fallbacks: [{'*': [spare]}]}";
    let app = catalog_app(&rows, settings, RED);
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
#[tokio::test]
async fn another_team_cannot_select_an_embedding_id(#[case] info: &str) {
    let rows = PRIVATE.replace("id: private", &format!("id: private{info}"));
    let app = catalog_app(&rows, "", RED);
    let request = SERVED.replace("served", "private");
    let _answer = post(app, &request, StatusCode::BAD_REQUEST).await;
}

#[tokio::test]
async fn proxy_admin_resolves_only_unambiguous_team_public_names() {
    let unique = catalog_app(PRIVATE, "", ADMIN);
    assert_mock(unique, SERVED, "private", &[2.0]).await;
    let other = PRIVATE
        .replace("blue", "red")
        .replace("internal", "other")
        .replace("id: private", "id: other");
    let rows = format!("{PRIVATE}\n{other}");
    let ambiguous = catalog_app(&rows, "", ADMIN);
    let answer = post(ambiguous, SERVED, StatusCode::BAD_REQUEST).await;
    let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert!(
        reply
            .error
            .message
            .contains("matches deployments from multiple teams")
    );
}

#[rstest]
#[case::blocked_id(
    ", blocked: true",
    "",
    StatusCode::SERVICE_UNAVAILABLE,
    "internal_server_error"
)]
#[case::blocked_wildcard("", ", blocked: true", StatusCode::FORBIDDEN, "permission_error")]
#[tokio::test]
async fn blocked_id_and_wildcard_keep_their_errors(
    #[case] id_info: &str,
    #[case] wildcard_info: &str,
    #[case] status: StatusCode,
    #[case] kind: &str,
) {
    let pinned = format!(
        "- {{model_name: regular, model_info: {{id: emb-pinned{id_info}}}, litellm_params: {{model: huggingface/org/pinned, mock_response: [2]}}}}"
    );
    let wildcard = GLOBAL.replace("id: global", &format!("id: global{wildcard_info}"));
    let app = catalog_app(&format!("{wildcard}\n{pinned}"), "", RED);
    let answer = post(app, r#"{"model":"emb-pinned","input":"hello"}"#, status).await;
    let reply: ErrorEnvelope = serde_json::from_slice(&answer).unwrap();
    assert_eq!(reply.error.error_type, kind);
    assert_eq!(reply.error.param, None);
    assert_eq!(reply.error.code, status.as_str());
}
