#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_provider_cancel::{
    BatchCancelDispatch as _, CancelTarget, CancelValues, VertexCancelCall,
};
use betterlite_core::api::batch_provider_create::http::BatchTransport;
use betterlite_core::api::batch_provider_create::transports::BatchCreateTransport as _;
use betterlite_core::api::batch_provider_create::{
    BatchProviderCreateCall, ProviderBatchCall, VertexCredentials,
};
use betterlite_core::api::batch_provider_list::call::{BatchListWindow, VertexBatchListCall};
use betterlite_core::api::batch_provider_read::BatchReadDispatch as _;
use betterlite_core::api::batch_provider_read::call::{
    BatchProviderReadCall, VertexBatchReadCall, VertexReadCredentials,
};
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_core::genai_setup::params::VertexCredentials as ListCredentials;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve_each};
use betterlite_openai::api::batch_records::{BatchIdRequest, WireDecodeLimits};
use betterlite_openai::batches::records::BatchStatus;
use betterlite_openai::batches::sdk::Timeout;
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use jiff::tz::{TimeZone, offset};
use secrecy::SecretString;
use tokio::task::JoinSet;
use uuid::Uuid;

use super::{CANCELLING, DEPLOYED, JOB, PAGE, TUNED, create, support::Fixture};
use crate::bedrock_dispatch::runtime::user_urls;
use crate::vertex_service_dispatch::gateway::{Gateway, LocalGateway};

fn gateway() -> Gateway {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("")
    .unwrap();
    let mut urls = user_urls(&config);
    // The test server listens on loopback.
    urls.validation = false;
    let limits = ApiLimits::default();
    let fallback = BatchTransport {
        client: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
        xai: config.sections.xai_identity.clone(),
        limits: WireDecodeLimits {
            max_json_bytes: limits.max_json_bytes,
            max_event_bytes: limits.max_event_bytes,
            max_items: limits.max_items,
        },
    };
    Gateway {
        fallback,
        urls,
        credentials: Arc::new(Fixture::new(&[]).credentials),
    }
}

fn submission(base: &str) -> BatchProviderCreateCall {
    let input = ProviderBatchCall {
        body: create(TUNED),
        api_base: Some(base.to_owned()),
        api_key: None,
        organization: None,
        api_version: None,
        vertex_project: Some("proj-a".to_owned()),
        vertex_location: Some("us-central1".to_owned()),
        vertex_credentials: Some(VertexCredentials::Text(SecretString::from("create"))),
        custom_endpoint: Some(false),
        timeout: 10.0,
        max_retries: None,
        is_async: true,
    };
    BatchProviderCreateCall::VertexAi(input)
}

#[tokio::test]
async fn gateway_posts_the_resolved_model_then_reads_with_a_separate_account() {
    let answers = [DEPLOYED, JOB, JOB].map(|body| reply("200 OK", &[], body));
    let server = serve_each(Vec::from(answers)).unwrap();
    let base = format!("http://{}/v1", server.address);
    let services = gateway();
    let batch = services.create(&submission(&base)).await.unwrap();
    assert_eq!(batch.id, "777");
    let read = VertexBatchReadCall {
        batch_id: batch.id,
        api_base: base,
        vertex_project: Some("proj-a".to_owned()),
        vertex_location: Some("us-central1".to_owned()),
        vertex_credentials: Some(VertexReadCredentials::Path(SecretString::from("reader"))),
        timeout: Timeout::Seconds(10.0),
        max_retries: None,
        is_async: true,
    };
    let answer = services
        .retrieve(&BatchProviderReadCall::VertexAi(Box::new(read)))
        .await
        .unwrap();
    assert_eq!(answer.status, BatchStatus::Validating);
    let calls = server.finish().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(
        calls[0]
            .line
            .starts_with("GET /v1/projects/proj-a/locations/us-central1/endpoints/222 ")
    );
    assert!(
        calls[1]
            .line
            .starts_with("POST /v1/projects/proj-a/locations/us-central1/batchPredictionJobs ")
    );
    assert!(calls[1].head.contains("Bearer tok-create"));
    assert!(calls[1].body.contains("/models/9"));
    assert!(calls[2].line.contains("/batchPredictionJobs/777 "));
    assert!(calls[2].head.contains("Bearer tok-reader"));
}

async fn created_in(services: &Gateway, base: &str, hours: i8) -> i64 {
    let read = VertexBatchReadCall {
        batch_id: "777".to_owned(),
        api_base: base.to_owned(),
        vertex_project: Some("proj-a".to_owned()),
        vertex_location: Some("us-central1".to_owned()),
        vertex_credentials: Some(VertexReadCredentials::Path(SecretString::from("reader"))),
        timeout: Timeout::Seconds(10.0),
        max_retries: None,
        is_async: true,
    };
    let zoned = LocalGateway {
        gateway: services,
        local: LocalTimeContext {
            zone: TimeZone::fixed(offset(hours)),
        },
        display_ids: Uuid::new_v4,
    };
    let call = BatchProviderReadCall::VertexAi(Box::new(read));
    zoned.retrieve(&call).await.unwrap().created_at
}

// the fixture's finish blocks on a TCP connect and a thread join, so it runs off the async worker
async fn finished(server: Serving<Vec<Captured>>) -> Vec<Captured> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap().unwrap()
}

#[tokio::test]
async fn batch_local_time() {
    let answers = [JOB, JOB].map(|body| reply("200 OK", &[], body));
    let server = serve_each(Vec::from(answers)).unwrap();
    let base = format!("http://{}/v1", server.address);
    let services = gateway();
    // createTime 2024-01-01T00:00:00Z read as a naive local time at UTC+9, then at UTC-5
    assert_eq!(created_in(&services, &base, 9).await, 1_704_034_800);
    assert_eq!(created_in(&services, &base, -5).await, 1_704_085_200);
    assert_eq!(finished(server).await.len(), 2);
}

#[tokio::test]
async fn batch_display_ids() {
    let answers = [DEPLOYED, JOB, DEPLOYED, JOB].map(|body| reply("200 OK", &[], body));
    let server = serve_each(Vec::from(answers)).unwrap();
    let base = format!("http://{}/v1", server.address);
    let first = Uuid::from_u128(0x1111_1111_1111_4111_8111_1111_1111_1111);
    let second = Uuid::from_u128(0x2222_2222_2222_4222_8222_2222_2222_2222);
    let supplied = Mutex::new(VecDeque::from([first, second]));
    let services = gateway();
    let named = LocalGateway {
        gateway: &services,
        local: LocalTimeContext {
            zone: TimeZone::UTC,
        },
        display_ids: || supplied.lock().unwrap().pop_front().unwrap(),
    };
    named.create(&submission(&base)).await.unwrap();
    named.create(&submission(&base)).await.unwrap();
    let calls = finished(server).await;
    assert_eq!(calls.len(), 4);
    let first_name = format!(r#""displayName":"litellm-vertex-batch-{first}""#);
    assert!(calls[1].body.contains(&first_name), "{}", calls[1].body);
    let second_name = format!(r#""displayName":"litellm-vertex-batch-{second}""#);
    assert!(calls[3].body.contains(&second_name), "{}", calls[3].body);
}

#[tokio::test]
async fn retrieval_rejects_an_unsupported_inline_account_before_fetching() {
    let fields = serde_json::from_str(r#"{"type":"gdch_service_account"}"#).unwrap();
    let read = VertexBatchReadCall {
        batch_id: "777".to_owned(),
        api_base: "http://127.0.0.1:0/v1".to_owned(),
        vertex_project: Some("proj-a".to_owned()),
        vertex_location: Some("us-central1".to_owned()),
        vertex_credentials: Some(VertexReadCredentials::ServiceAccount(fields)),
        timeout: Timeout::Seconds(10.0),
        max_retries: None,
        is_async: true,
    };
    let call = BatchProviderReadCall::VertexAi(Box::new(read));
    let failure = gateway().retrieve(&call).await.unwrap_err();
    assert_eq!(failure.status(), Some(500));
    assert!(failure.to_string().contains("gdch_service_account"));
}

#[tokio::test]
async fn gateway_lists_and_returns_the_job_after_cancellation() {
    let answers = [PAGE, "{}", CANCELLING].map(|body| reply("200 OK", &[], body));
    let server = serve_each(Vec::from(answers)).unwrap();
    let base = format!("http://{}/v1", server.address);
    let services = gateway();
    check_listing(&services, &base).await;
    let request = BatchIdRequest {
        batch_id: Some("777".to_owned()),
        extra_headers: None,
        extra_body: None,
        timeout: None,
    };
    let values = CancelValues {
        is_async: true,
        batch_id: "777",
        request: &request,
        timeout: &FineTuningTimeout::Seconds(10.0),
        max_retries: None,
    };
    let secret = SecretString::from("owner");
    let target = CancelTarget::Vertex(VertexCancelCall {
        values,
        api_base: Some(&base),
        vertex_project: Some("proj-a"),
        vertex_location: Some("us-central1"),
        vertex_credentials: Some(&secret),
    });
    let after = services.cancel(target).await.unwrap();
    assert_eq!(after.status, BatchStatus::Cancelling);
    let calls = server.finish().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls[0].line.contains("pageSize=25&pageToken=page-2"));
    assert!(calls[0].head.contains("Bearer tok-lister"));
    assert!(calls[1].line.starts_with("POST "));
    assert!(calls[1].line.contains("/777:cancel "));
    assert!(calls[1].head.contains("Bearer tok-owner"));
    assert!(calls[2].line.starts_with("GET "));
    assert!(calls[2].line.contains("/777 "));
    assert!(calls[2].head.contains("Bearer tok-owner"));
}

async fn check_listing(services: &Gateway, base: &str) {
    let window = BatchListWindow {
        after: Some("page-2".to_owned()),
        limit: Some(25),
        timeout: Timeout::Seconds(10.0),
    };
    let listing = VertexBatchListCall {
        api_base: base.to_owned(),
        vertex_project: Some("proj-a".to_owned()),
        vertex_location: Some("us-central1".to_owned()),
        vertex_credentials: Some(ListCredentials::Path("lister".to_owned())),
        max_retries: None,
    };
    let page = services.list(window, listing).await.unwrap();
    assert_eq!(page.next_page_token, Some(Some("page-3".to_owned())));
    assert_eq!(page.has_more, Some(true));
    assert_eq!(page.data[0].id, "777");
}
