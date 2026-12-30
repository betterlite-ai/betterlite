#![cfg(test)]

mod batches;
mod catalog;
mod file_reads;
mod support;
mod uploads;
mod vector_stores;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use betterlite_config::loader::{ConfigLoader, parse_view};
use betterlite_core::api::vertex_service_bindings::deployment_fields;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve_each};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::task::JoinSet;

use self::support::{FILES, Scenario, boot, call};
use crate::api::batch_list_route::credentials::text_field;
use crate::routes::tests::router;
use crate::state::ServerState;

const CREDENTIALS: &str = "
general_settings: {master_key: sk-live}
credential_list:
  - credential_name: named
    credential_info: {}
    credential_values: {vertex_project: named-project, vertex_location: us-east1, vertex_credentials: 'NAMED'}
model_list:
";

// the oracle case's service account under another client_email, so the self-signed bearer token names the account
fn account(config: &str, placeholder: &str, name: &str) -> String {
    let source = FILES.replace("{{upstream}}", "http://127.0.0.1:1");
    let (case, _) = parse_view::<Scenario>(&source).unwrap();
    let loaded = ConfigLoader { lookup: case.env }
        .load(&case.config)
        .unwrap();
    let fields = deployment_fields(&loaded, 0).unwrap();
    let document = text_field(&fields, "vertex_credentials").unwrap();
    let email = format!("{name}@{name}.iam.gserviceaccount.com");
    let signed = document.replace("oracle@oracle-project.iam.gserviceaccount.com", &email);
    config.replace(placeholder, &signed)
}

fn signer(captured: &Captured) -> String {
    let (_, bearer) = captured.head.split_once("Bearer ").unwrap();
    let token = bearer.split_whitespace().next().unwrap();
    let claims = token.split('.').nth(1).unwrap();
    String::from_utf8(URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap()
}

fn page(project: &str, job: &str) -> Vec<u8> {
    let name = format!("projects/{project}/locations/us-central1/batchPredictionJobs/{job}");
    let body = format!(
        r#"{{"batchPredictionJobs":[{{"name":"{name}","state":"JOB_STATE_RUNNING","createTime":"2024-01-01T00:00:00.000000Z"}}],"nextPageToken":"next"}}"#
    );
    reply("200 OK", &[], &body)
}

// a deployment the running router gains after the routes were built, normalized the way startup rows are
fn add_after_startup(server: &ServerState, config: &str, entry: &str) {
    let donor = boot(&Scenario {
        config: format!("{config}{entry}"),
        env: BTreeMap::new(),
    });
    let row = donor.shared.router.get().unwrap().catalog_snapshot().models[0].clone();
    let live = server.shared.router.get().unwrap();
    let mut catalog = live.catalog_snapshot();
    Arc::make_mut(&mut catalog).push(row);
    *live.catalog.write().unwrap() = catalog;
}

// the fixture's finish blocks on a TCP connect and a thread join, so it runs off the async worker
async fn finished(server: Serving<Vec<Captured>>) -> Vec<Captured> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap().unwrap()
}

async fn list(gateway: Router, query: &str) -> String {
    let request = Request::get(format!("/v1/batches?{query}"))
        .header("authorization", "Bearer sk-live")
        .body(Body::empty())
        .unwrap();
    call(gateway, request, StatusCode::OK).await
}

#[tokio::test]
async fn live_batch_model() {
    let openai = r#"{"object":"list","data":[],"first_id":null,"last_id":null,"has_more":false}"#;
    let answers = vec![page("named-project", "777"), reply("200 OK", &[], openai)];
    let upstream = serve_each(answers).unwrap();
    let base = format!("http://{}", upstream.address);
    let config = account(CREDENTIALS, "NAMED", "named");
    let seed = format!(
        "  - {{model_name: seed, litellm_params: {{model: openai/gpt-4o, api_base: '{base}/v1', api_key: sk-seed}}, model_info: {{id: seed-id}}}}\n"
    );
    let server = boot(&Scenario {
        config: format!("{config}{seed}"),
        env: BTreeMap::new(),
    });
    let gateway = router(Arc::clone(&server), Router::new(), Router::new());
    let late = format!(
        "  - model_name: late\n    litellm_params: {{model: vertex_ai/gemini-2.5-flash, api_base: '{base}', litellm_credential_name: named, vertex_project: inline-project, vertex_location: us-central1, vertex_credentials: 'INLINE'}}\n    model_info: {{id: late-id}}\n"
    );
    add_after_startup(&server, &config, &account(&late, "INLINE", "inline"));
    let body = list(gateway.clone(), "model=late").await;
    assert!(
        body.contains(r#""id":"batch_bGl0ZWxsbTo3Nzc7bW9kZWwsbGF0ZQ""#),
        "{body}"
    );
    // a non-Vertex row the router selects keeps its startup transport credentials
    list(gateway, "model=seed").await;
    let calls = finished(upstream).await;
    assert_eq!(calls.len(), 2);
    assert!(
        calls[1].line.starts_with("GET /v1/batches"),
        "{}",
        calls[1].line
    );
    assert!(calls[1].head.contains("Bearer sk-seed"));
    let path = "/projects/named-project/locations/us-east1/batchPredictionJobs";
    assert!(calls[0].line.contains(path), "{}", calls[0].line);
    let claims = signer(&calls[0]);
    assert!(claims.contains("named@named.iam"), "{claims}");
    assert!(!claims.contains("inline@"), "{claims}");
}

#[tokio::test]
async fn live_batch_targets() {
    let answers = vec![page("active-project", "701"), page("named-project", "702")];
    let upstream = serve_each(answers).unwrap();
    let base = format!("http://{}", upstream.address);
    let row = |id: &str, extra: &str| {
        format!(
            "  - model_name: fleet\n    litellm_params: {{model: vertex_ai/gemini-2.5-flash, api_base: '{base}', vertex_location: us-central1, {extra}}}\n    model_info: {{id: {id}{}}}\n",
            if id == "inactive" {
                ", supported_environments: [development]"
            } else {
                ""
            }
        )
    };
    let startup = format!(
        "{}{}",
        row(
            "inactive",
            "vertex_project: inactive-project, vertex_credentials: 'INACTIVE'"
        ),
        row(
            "active",
            "vertex_project: active-project, vertex_credentials: 'ACTIVE'"
        ),
    );
    let config = account(CREDENTIALS, "NAMED", "named");
    let rows = account(
        &account(&startup, "INACTIVE", "inactive"),
        "ACTIVE",
        "active",
    );
    let env = BTreeMap::from([("LITELLM_ENVIRONMENT".to_owned(), "production".to_owned())]);
    let server = boot(&Scenario {
        config: format!("{config}{rows}"),
        env,
    });
    let gateway = router(Arc::clone(&server), Router::new(), Router::new());
    add_after_startup(
        &server,
        &config,
        &row("late", "litellm_credential_name: named"),
    );
    let body = list(gateway, "target_model_names=fleet").await;
    let first = body.find(r#""id":"701""#).unwrap();
    assert!(body.find(r#""id":"702""#).unwrap() > first, "{body}");
    let calls = finished(upstream).await;
    assert_eq!(calls.len(), 2);
    assert!(calls[0].line.contains("/projects/active-project/"));
    assert!(signer(&calls[0]).contains("active@active.iam"));
    // the named credential fills the project the row left unset, and the row's own location stays
    assert!(
        calls[1]
            .line
            .contains("/projects/named-project/locations/us-central1/"),
        "{}",
        calls[1].line
    );
    assert!(signer(&calls[1]).contains("named@named.iam"));
    assert!(
        calls
            .iter()
            .all(|seen| !seen.line.contains("inactive-project"))
    );
}
