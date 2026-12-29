#![cfg(test)]

use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::video_router_calls::types::VideoCallKind;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::time::Duration;
use tower::ServiceExt as _;

use super::{JOB, boot, captured, request};
use crate::state::auth_key_lookup::tests::database;
use crate::state::shared::routed_stores;

#[rstest]
#[case::restricted(true)]
#[case::permitted(false)]
#[tokio::test]
async fn fallback_access(#[case] enforce: bool) {
    let fixture = database().await;
    let headers = &[("content-type", "application/json")];
    let failure = reply(
        "500 Internal Server Error",
        headers,
        r#"{"error":{"message":"unavailable"}}"#,
    );
    let primary = serve(failure, Duration::ZERO).unwrap();
    let fallback = serve(reply("200 OK", headers, JOB), Duration::ZERO).unwrap();
    let source = format!(
        "general_settings:
  database_url: '{}'
  master_key: oracle-master
  enforce_fallback_model_access: {enforce}
  enforce_fallback_budget: false
router_settings:
  num_retries: 0
  fallbacks: [{{cinema: [private]}}]
model_list:
  - model_name: cinema
    litellm_params: {{model: openai/sora-2, api_key: primary, api_base: 'http://{}'}}
    model_info: {{id: fixed}}
  - model_name: private
    litellm_params: {{model: openai/sora-2-pro, api_key: backup, api_base: 'http://{}'}}
    model_info: {{id: backup}}",
        fixture.options.url.expose_secret(),
        primary.address,
        fallback.address
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let (app, state) = boot(&config).await;
    let stores = routed_stores(&state).unwrap();
    let client = stores.writer.session().await.unwrap();
    client.execute(r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_role) VALUES ('viewer','internal_user')"#, &[]).await.unwrap();
    client.execute(r#"INSERT INTO "LiteLLM_VerificationToken" (token,user_id,blocked,models) VALUES ($1,'viewer',false,'{cinema}')"#, &[&hash_token("sk-video-viewer")]).await.unwrap();
    drop(client);
    let mut call = request(VideoCallKind::Generation);
    call.headers_mut()
        .insert("authorization", "Bearer sk-video-viewer".parse().unwrap());
    let response = app.oneshot(call).await.unwrap();
    assert_eq!(
        captured(primary).await.unwrap().line,
        "POST /videos HTTP/1.1"
    );
    if enforce {
        assert!(response.status().is_server_error());
        assert!(matches!(
            captured(fallback).await,
            Err(FixtureError::NoRequest)
        ));
    } else {
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            captured(fallback).await.unwrap().line,
            "POST /videos HTTP/1.1"
        );
    }
    fixture.close_async().await.unwrap();
}
