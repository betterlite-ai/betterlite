#![cfg(test)]

use axum::Router;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_models::decisions::Json;
use rstest::rstest;
use std::sync::Arc;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{BTreeMap, OK, answer_of, delete, deployment, gateway, router, seen_lines, upstream};
use crate::routes::tests::state_in;

#[rstest]
#[case::provider("/bedrock/v1/files/s3://shared/litellm-bedrock-files/f", true)]
#[case::wrong_provider("/bedrock/v1/files/s3://model-only/litellm-bedrock-files/f", false)]
#[case::model("/files/s3://model-only/litellm-bedrock-files/f?model=m", true)]
#[case::wrong_model("/files/s3://shared/litellm-bedrock-files/f?model=m", false)]
#[case::legacy("/files/s3://model-only/archive/f?model=m", false)]
#[tokio::test]
async fn storage_authority(#[case] path: &str, #[case] accepted: bool) {
    let (base, seen, _tasks) = upstream(StatusCode::NO_CONTENT, "").await;
    let endpoint = base.trim_end_matches("/v1");
    let models = deployment("m", "d", &base).replace(
        "openai/gpt-4o",
        &format!(
            "bedrock/files
      s3_endpoint_url: {endpoint}
      s3_bucket_name: model-only
      s3_region_name: us-east-1
      s3_access_key_id: signing-id
      s3_secret_access_key: secret
      allow_legacy_cloud_file_ids: true"
        ),
    );
    let environment = BTreeMap::from([("AWS_S3_BUCKET_NAME".to_owned(), "shared".to_owned())]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&format!(
        "general_settings: {{master_key: sk-test}}\n{models}"
    ))
    .unwrap();
    let state = state_in(&config, environment);
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    let app = router(state, Router::new(), Router::new());
    let (status, body) = answer_of(app.oneshot(delete(path)).await.unwrap()).await;
    if accepted {
        assert_eq!(status, StatusCode::OK, "{body}");
        let lines = seen_lines(&seen);
        assert_eq!(lines.len(), 1);
        assert!(lines.first().unwrap().contains("Credential=signing-id/"));
    } else {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(seen_lines(&seen).is_empty());
    }
}

#[rstest]
#[case::provider("/openai/v1/files/f")]
#[case::model("/files/f?model=m")]
#[tokio::test]
async fn live_credentials(#[case] path: &str) {
    let (base, seen, _tasks) = upstream(StatusCode::OK, OK).await;
    let models = deployment("m", "d", "http://127.0.0.1:1/v1").replace(
        "openai/gpt-4o",
        "openai/gpt-4o\n      litellm_credential_name: old",
    );
    let (server, _) = gateway(&format!(
        "{models}credential_list:\n  - credential_name: old\n    credential_info: {{}}\n    credential_values: {{api_base: 'http://127.0.0.1:2/v1', api_key: sk-old}}\n"
    ));
    let live = server.shared.router.get().unwrap();
    let app = router(server, Router::new(), Router::new());
    let mut catalog = live.catalog_snapshot();
    let row = Arc::make_mut(&mut catalog).models.first_mut().unwrap();
    assert_eq!(row.id(), Some("d"));
    row.litellm_params.shift_remove("litellm_credential_name");
    row.litellm_params
        .insert("api_key".to_owned(), Json::Text("sk-current".to_owned()));
    row.litellm_params
        .insert("api_base".to_owned(), Json::Text(base));
    *live.catalog.write().unwrap() = catalog;
    let (status, body) = answer_of(app.oneshot(delete(path)).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(seen_lines(&seen), ["DELETE /v1/files/f Bearer sk-current"]);
}

#[tokio::test]
async fn assume_role_session_tags() {
    let xml = "<AssumeRoleResponse><AssumeRoleResult><Credentials><AccessKeyId>assumed</AccessKeyId><SecretAccessKey>secret</SecretAccessKey><SessionToken>temporary</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration></Credentials></AssumeRoleResult></AssumeRoleResponse>";
    let provider = serve_each(vec![
        reply("200 OK", &[("content-type", "text/xml")], xml),
        reply("204 No Content", &[], ""),
    ])
    .unwrap();
    let base = format!("http://{}", provider.address);
    let models = deployment("m", "d", &base).replace(
        "openai/gpt-4o",
        &format!(
            "bedrock/files
      s3_endpoint_url: {base}
      s3_bucket_name: allowed
      aws_region_name: us-east-1
      aws_access_key_id: key
      aws_secret_access_key: secret
      aws_sts_endpoint: {base}
      aws_session_name: file-deletion
      aws_role_name: arn:aws:iam::123456789012:role/deleter
      aws_session_tags: [{{Key: team, Value: files}}]"
        ),
    );
    let (state, _) = gateway(&models);
    let app = router(state, Router::new(), Router::new());
    let request = delete("/files/s3://allowed/litellm-bedrock-files/f?model=m");
    let (status, body) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || provider.finish());
    let calls = tasks.join_next().await.unwrap().unwrap().unwrap();
    let [sts, s3] = calls.as_slice() else {
        panic!("expected STS and S3 requests")
    };
    assert!(sts.body.contains("Action=AssumeRole"));
    assert!(sts.body.contains("Tags.member.1.Key=team"));
    assert!(sts.body.contains("Tags.member.1.Value=files"));
    assert!(s3.head.contains("Credential=assumed/"));
}
