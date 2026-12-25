#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_provider::api::fine_tuning_dispatch::send::WireDispatch;
use betterlite_provider::api::fine_tuning_dispatch::vertex::VertexTuning;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use tokio::sync::Mutex as AsyncMutex;

use super::TuningCore;
use crate::rag_calls::deps::{resolve_environment, vertex_cache};
use crate::tuning_calls::convert::{CreateCall, NativeCall, ReadCall};

const JOB: &str = r#"{"id":"ft_a","object":"fine_tuning.job","created_at":1720000000,"model":"gpt-4o-mini","status":"queued","training_file":"file_train","organization_id":"org_a","result_files":[],"seed":3,"hyperparameters":{"n_epochs":3}}"#;
const PAGE: &str = r#"{"object":"list","data":[{"id":"ft_page"}],"has_more":false}"#;

fn build_core() -> TuningCore {
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &environment).expect("the proxy resolves");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("the outbound client builds");
    let ((_pool, _tls, _proxy, stack), chain, vertex_settings, _url_policy) =
        resolve_environment(&environment).expect("the session environment resolves");
    TuningCore {
        vertex: VertexTuning {
            cache: vertex_cache(&stack, &chain, &vertex_settings),
            catalog: Arc::new(ModelCatalog::default()),
        },
        secrets: LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(AsyncMutex::new(environment.clone())),
        },
        environment,
        dispatch: WireDispatch { client },
    }
}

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
    let core = build_core();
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
    let core = build_core();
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
