#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_vertex::token_cache::key::CredentialKey;
use betterlite_vertex::token_cache::record::{CacheRecord, CredentialSnapshot};
use secrecy::SecretString;

use super::TuningCore;
use crate::tuning_calls::convert::{CreateCall, NativeCall, ReadCall};
use crate::tuning_calls::error::Raised;

const JOB: &str = r#"{"id":"ft_a","object":"fine_tuning.job","created_at":1720000000,"model":"gpt-4o-mini","status":"queued","training_file":"file_train","organization_id":"org_a","result_files":[],"seed":3,"hyperparameters":{"n_epochs":3}}"#;
const PAGE: &str = r#"{"object":"list","data":[{"id":"ft_page"}],"has_more":false}"#;

fn create_call(api_base: &str) -> CreateCall {
    let source = format!(
        r#"{{"call":{{"model":"gpt-4o-mini","training_file":"file_train"}},"settings":{{"api_base":"{api_base}","api_key":"sk-test"}}}}"#
    );
    serde_json::from_str(&source).expect("the create call parses")
}

fn read_call(api_base: &str) -> ReadCall {
    let source = format!(
        r#"{{"input":{{"list":{{"limit":2}}}},"settings":{{"api_base":"{api_base}","api_key":"sk-test"}}}}"#
    );
    serde_json::from_str(&source).expect("the read call parses")
}

fn serve_body(body: &str) -> Serving {
    serve(
        reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .expect("the fixture server starts")
}

#[tokio::test]
async fn session_create_answers_the_job_json() {
    let serving = serve_body(JOB);
    let base = format!("http://{}/v1", serving.address);
    let call = create_call(&base);
    let core = TuningCore::build(BTreeMap::new()).unwrap();
    let text = core
        .execute(NativeCall::Create(Box::new(call)))
        .await
        .expect("the create answers the job");
    let Json::Object(fields) = serde_json::from_str::<Json>(&text).expect("the job is JSON") else {
        panic!("the job is an object");
    };
    assert_eq!(fields.get("id"), Some(&Json::Text("ft_a".to_owned())));
    let request = serving.finish().expect("the server saw the request");
    assert_eq!(request.line, "POST /v1/fine_tuning/jobs HTTP/1.1");
}

#[tokio::test]
async fn session_read_answers_the_page_json() {
    let serving = serve_body(PAGE);
    let base = format!("http://{}/v1", serving.address);
    let call = read_call(&base);
    let core = TuningCore::build(BTreeMap::new()).unwrap();
    let text = core
        .execute(NativeCall::Read(Box::new(call)))
        .await
        .expect("the read answers the page");
    let parsed = serde_json::from_str::<Json>(&text).expect("the page is JSON");
    assert!(matches!(parsed, Json::Object(_)));
    assert!(text.contains("ft_page"));
    let request = serving.finish().expect("the server saw the request");
    assert_eq!(request.line, "GET /v1/fine_tuning/jobs?limit=2 HTTP/1.1");
}

#[tokio::test]
async fn session_reads_azure_secrets() {
    let serving = serve_body(PAGE);
    let environment = BTreeMap::from([
        (
            "AZURE_API_BASE".to_owned(),
            format!("http://{}", serving.address),
        ),
        ("AZURE_API_VERSION".to_owned(), "2024-06-01".to_owned()),
        ("AZURE_API_KEY".to_owned(), "session-key".to_owned()),
    ]);
    let core = TuningCore::build(environment).unwrap();
    let call: ReadCall =
        serde_json::from_str(r#"{"input":{"list":{"provider":"azure"}},"settings":{}}"#).unwrap();
    core.execute(NativeCall::Read(Box::new(call)))
        .await
        .unwrap();
    let request = serving.finish().unwrap();
    assert_eq!(
        request.line,
        "GET /openai/fine_tuning/jobs?api-version=2024-06-01 HTTP/1.1"
    );
    assert!(
        request
            .head
            .lines()
            .any(|line| line.eq_ignore_ascii_case("api-key: session-key"))
    );
}

#[tokio::test]
async fn session_vertex_create_uses_the_session_cache_and_live_project() {
    let core = TuningCore::build(BTreeMap::new()).unwrap();
    let env = &core.secrets.environment;
    env.lock()
        .await
        .insert("VERTEXAI_PROJECT".to_owned(), "p1".to_owned());
    let key = CredentialKey {
        credential: Some(SecretString::from("credentials.json")),
        project: Some("p1".to_owned()),
    };
    // A cached record without a token fails differently from loading a missing credentials file.
    let record = CacheRecord::Paired {
        credential: Arc::new(CredentialSnapshot {
            token: None,
            state: None,
            expires_at: None,
            expired: None,
            valid: None,
            quota_project_id: None,
            project_id: None,
        }),
        project: None,
    };
    core.vertex.cache.store_record(key, record);
    let call: CreateCall = serde_json::from_str(
        r#"{"call":{"model":"gemini-1.5-pro","training_file":"gs://bucket/train.jsonl","custom_llm_provider":"vertex_ai","params":{"vertex_credentials":"credentials.json","vertex_location":"us-central1"}}}"#,
    ).unwrap();
    let Err(Raised::Failure(failure)) = core.execute(NativeCall::Create(Box::new(call))).await
    else {
        panic!("the session should report the failed token lookup");
    };
    assert_eq!(failure.kind, "Exception");
    let message = failure.message;
    assert!(
        message.contains("Could not resolve credentials token"),
        "{message}"
    );
    assert_eq!(failure.status_code, None);
}
