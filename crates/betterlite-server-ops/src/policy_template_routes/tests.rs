#![cfg(test)]
#![cfg_attr(
    test,
    expect(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        clippy::too_many_lines,
        reason = "each test states one LiteLLM behavior as a single scenario, and serde_json's json! macro builds the JSON bodies LiteLLM exchanges"
    )
)]

use std::ffi::OsStr;
use std::fs;
use std::future::{Future, ready};
use std::path::PathBuf;
use std::str;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse as _;
use betterlite_policy::competitor_enrich::settings::CompetitorSettings;
use betterlite_policy::template_catalog::TemplateRecord;
use futures_util::Stream;
use rstest::rstest;
use serde_json::json;
use tokio::time::sleep;
use tower::ServiceExt as _;

use betterlite_server_base::keepalive_interval::PingSetting;

use super::error::EnrichError;
use super::model::{CompetitorModelClient, ModelClientError};
use super::request::{EnrichRequestError, EnrichTemplateRequest, decode_enrich_request};
use super::routes;
use super::validate::{definitions, validate_enrichment_request};
use super::{ENRICH_PATH, PolicyTemplateState, STREAM_PATH};

#[derive(Clone)]
struct FakeClient {
    discovery: Result<String, ModelClientError>,
    variations: Result<String, ModelClientError>,
    deltas: Vec<Result<String, ModelClientError>>,
    stream_error: Option<ModelClientError>,
    delay: Option<Duration>,
    seen: Arc<Mutex<Vec<String>>>,
}

impl CompetitorModelClient for FakeClient {
    fn complete(
        &self,
        model: &str,
        prompt: &str,
        temperature: f64,
    ) -> impl Future<Output = Result<String, ModelClientError>> + Send {
        self.seen
            .lock()
            .unwrap()
            .push(format!("{model}@{temperature}"));
        let reply = if prompt.starts_with("For each company/brand name below") {
            self.variations.clone()
        } else {
            self.discovery.clone()
        };
        ready(reply)
    }

    fn stream_text(
        &self,
        model: &str,
        _prompt: &str,
        temperature: f64,
    ) -> impl Future<
        Output = Result<
            impl Stream<Item = Result<String, ModelClientError>> + Send,
            ModelClientError,
        >,
    > + Send {
        self.seen
            .lock()
            .unwrap()
            .push(format!("{model}@{temperature}"));
        let deltas = self.deltas.clone();
        let failure = self.stream_error.clone();
        let delay = self.delay;
        async move { failure.map_or_else(|| Ok(delta_stream(deltas, delay)), Err) }
    }
}

fn delta_stream(
    deltas: Vec<Result<String, ModelClientError>>,
    delay: Option<Duration>,
) -> impl Stream<Item = Result<String, ModelClientError>> + Send {
    async_stream::stream! {
        if let Some(pause) = delay {
            sleep(pause).await;
        }
        for delta in deltas {
            yield delta;
        }
    }
}

const fn state(
    client: FakeClient,
    maximum: usize,
    temperature: f64,
    ping_interval: Option<PingSetting>,
) -> PolicyTemplateState<FakeClient> {
    PolicyTemplateState {
        client,
        settings: CompetitorSettings {
            max_competitor_names: maximum,
            temperature,
        },
        ping_interval,
    }
}

fn app(client: FakeClient) -> Router {
    routes(state(client, 100, 0.3_f64, None))
}

fn body_for(
    template_id: &str,
    parameters: &TemplateRecord,
    competitors: Option<&[String]>,
    instruction: Option<&str>,
) -> String {
    json!({
        "template_id": template_id,
        "parameters": parameters,
        "competitors": competitors,
        "instruction": instruction,
    })
    .to_string()
}

async fn post(client: FakeClient, path: &str, body: String) -> (StatusCode, String) {
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app(client).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn send(router: Router, path: &str, body: String) {
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    to_bytes(response.into_body(), usize::MAX).await.unwrap();
}

fn parsed(text: &str) -> TemplateRecord {
    serde_json::from_str(text).unwrap()
}

fn event_list(text: &str) -> Vec<TemplateRecord> {
    text.split("\n\n")
        .filter_map(|frame| frame.strip_prefix("data: "))
        .map(parsed)
        .collect()
}

fn event_types(events: &[TemplateRecord]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect()
}

fn keywords(words: &TemplateRecord) -> Vec<&str> {
    words
        .as_array()
        .unwrap()
        .iter()
        .map(|word| word["keyword"].as_str().unwrap())
        .collect()
}

fn guardrail(body: &TemplateRecord, name: &str) -> TemplateRecord {
    body["guardrailDefinitions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|definition| definition["guardrail_name"] == name)
        .unwrap()
        .clone()
}

fn request_for(template_id: &str, parameters: &str) -> EnrichTemplateRequest {
    let raw = format!(r#"{{"template_id":"{template_id}","parameters":{parameters}}}"#);
    decode_enrich_request(raw.as_bytes(), 100).unwrap()
}

#[test]
fn decode_accepts_the_declared_fields_and_ignores_unknown_keys() {
    let raw = br#"{"template_id":"aviation-operations-security","parameters":{"brand_name":"Acme"},
        "model":"gpt-4o","competitors":["Acme","Globex"],"instruction":"add","unknown":1}"#;
    let request = decode_enrich_request(raw, 100).unwrap();
    assert_eq!(request.template_id, "aviation-operations-security");
    assert_eq!(request.model.as_deref(), Some("gpt-4o"));
    assert_eq!(request.competitors.unwrap().len(), 2);
    assert_eq!(request.instruction.as_deref(), Some("add"));
}

#[rstest]
#[case::empty(&b""[..])]
#[case::truncated(&br#"{"template_id": "#[..])]
#[case::null(&b"null"[..])]
fn decode_rejects_malformed_json_with_the_shared_422(#[case] raw: &[u8]) {
    let error = decode_enrich_request(raw, 100).unwrap_err();
    assert_eq!(
        error.into_response().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[rstest]
#[case::missing_template_id(&br#"{"parameters":{}}"#[..])]
#[case::missing_parameters(&br#"{"template_id":"x"}"#[..])]
fn decode_rejects_a_missing_template_id_or_parameters(#[case] raw: &[u8]) {
    let error = decode_enrich_request(raw, 100).unwrap_err();
    assert_eq!(
        error.into_response().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[rstest]
#[case::string_competitors(
    &br#"{"template_id":"x","parameters":{},"competitors":"Acme"}"#[..],
    "competitors",
    "list_type",
    "Input should be a valid list"
)]
#[case::number_template_id(
    &br#"{"template_id":7,"parameters":{}}"#[..],
    "template_id",
    "string_type",
    "Input should be a valid string"
)]
#[tokio::test]
async fn decode_rejects_a_mistyped_field_with_the_pydantic_issue(
    #[case] raw: &[u8],
    #[case] field: &str,
    #[case] kind: &str,
    #[case] msg: &str,
) {
    let response = decode_enrich_request(raw, 100).unwrap_err().into_response();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        parsed(str::from_utf8(&bytes).unwrap()),
        json!({"detail": [{"type": kind, "loc": ["body", field], "msg": msg}]})
    );
}

#[test]
fn decode_rejects_more_than_the_maximum_competitors() {
    let raw = br#"{"template_id":"x","parameters":{},"competitors":["a","b","c"]}"#;
    let error = decode_enrich_request(raw, 2).unwrap_err();
    assert!(matches!(
        error,
        EnrichRequestError::TooLong {
            maximum: 2,
            length: 3
        }
    ));
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[test]
fn decode_accepts_exactly_the_maximum_competitors() {
    let raw = br#"{"template_id":"x","parameters":{},"competitors":["a","b"]}"#;
    let request = decode_enrich_request(raw, 2).unwrap();
    assert_eq!(request.competitors.unwrap().len(), 2);
}

#[test]
fn validate_rejects_an_unknown_template() {
    let request = request_for("no-such-template", r#"{"brand_name":"Acme"}"#);
    let error = validate_enrichment_request(&request, 100).unwrap_err();
    assert!(matches!(error, EnrichError::NotFound { .. }));
    assert_eq!(error.status(), StatusCode::NOT_FOUND);
    assert_eq!(error.to_string(), "Template 'no-such-template' not found");
}

#[test]
fn validate_rejects_a_template_without_llm_enrichment() {
    let request = request_for("baseline-pii-protection", r#"{"brand_name":"Acme"}"#);
    let error = validate_enrichment_request(&request, 100).unwrap_err();
    assert!(matches!(error, EnrichError::NotEnrichable));
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        error.to_string(),
        "Template does not support LLM enrichment"
    );
}

#[test]
fn validate_rejects_too_many_competitors_with_its_own_400() {
    let mut request = request_for("aviation-operations-security", r#"{"brand_name":"Acme"}"#);
    request.competitors = Some(vec![
        String::from("a"),
        String::from("b"),
        String::from("c"),
    ]);
    let error = validate_enrichment_request(&request, 2).unwrap_err();
    assert!(matches!(
        error,
        EnrichError::TooManyCompetitors { maximum: 2 }
    ));
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error.to_string(), "competitors list exceeds maximum of 2");
}

#[test]
fn validate_accepts_exactly_the_maximum_competitors() {
    let mut request = request_for("aviation-operations-security", r#"{"brand_name":"Acme"}"#);
    request.competitors = Some(vec![String::from("a"), String::from("b")]);
    let validated = validate_enrichment_request(&request, 2).unwrap();
    assert_eq!(validated.brand_name, "Acme");
}

#[rstest]
#[case::absent("{}")]
#[case::null(r#"{"brand_name":null}"#)]
#[case::false_value(r#"{"brand_name":false}"#)]
#[case::zero(r#"{"brand_name":0}"#)]
#[case::empty_string(r#"{"brand_name":""}"#)]
#[case::empty_list(r#"{"brand_name":[]}"#)]
#[case::empty_object(r#"{"brand_name":{}}"#)]
#[case::number(r#"{"brand_name":5}"#)]
fn validate_requires_a_truthy_brand_parameter(#[case] parameters: &str) {
    let request = request_for("aviation-operations-security", parameters);
    let error = validate_enrichment_request(&request, 100).unwrap_err();
    assert!(
        matches!(error, EnrichError::MissingParameter { .. }),
        "{parameters}"
    );
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error.to_string(), "Parameter 'brand_name' is required");
}

#[test]
fn validate_accepts_a_brand_name_and_returns_the_template_parts() {
    let request = request_for("aviation-operations-security", r#"{"brand_name":"Acme"}"#);
    let validated = validate_enrichment_request(&request, 100).unwrap();
    assert_eq!(validated.brand_name, "Acme");
    assert!(validated.discovery_prompt.contains("competitors of Acme"));
    assert!(!validated.discovery_prompt.contains("{{brand_name}}"));
    assert!(!validated.definitions.is_empty());
}

#[test]
fn validate_treats_a_null_guardrail_definitions_as_empty() {
    let template: TemplateRecord =
        serde_json::from_str(r#"{"guardrailDefinitions":null}"#).unwrap();
    assert!(definitions(&template).unwrap().is_empty());
    let broken: TemplateRecord = serde_json::from_str(r#"{"guardrailDefinitions":{}}"#).unwrap();
    let error = definitions(&broken).unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[test]
fn enrich_errors_carry_the_http_exception_facts() {
    let facts = EnrichError::not_found("missing").facts();
    assert_eq!(facts.class_name, "HTTPException");
    assert_eq!(
        facts.message.as_deref(),
        Some("Template 'missing' not found")
    );
    assert_eq!(facts.status_code, Some(404));
    assert_eq!(facts.response_status_code, Some(404));
}

#[test]
fn internal_enrich_errors_answer_with_the_shared_internal_body() {
    let response = EnrichError::internal("boom").into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
}

#[tokio::test]
async fn enrich_returns_the_three_keys_for_given_competitors() {
    let fake = FakeClient {
        discovery: Ok(String::new()),
        variations: Ok(String::from("Acme: Akme\nGlobex: Gex")),
        deltas: Vec::new(),
        stream_error: None,
        delay: None,
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let body = body_for(
        "aviation-operations-security",
        &json!({"brand_name": "Brand"}),
        Some(&[String::from("Acme"), String::from("Globex")][..]),
        None,
    );
    let (status, text) = post(fake, ENRICH_PATH, body).await;
    assert_eq!(status, StatusCode::OK);
    let answer = parsed(&text);
    let mut keys: Vec<&str> = answer
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "competitor_variations",
            "competitors",
            "guardrailDefinitions"
        ]
    );
    assert_eq!(answer["competitors"], json!(["Acme", "Globex"]));
    assert_eq!(
        answer["competitor_variations"],
        json!({"Acme": ["Akme"], "Globex": ["Gex"]})
    );
    let words = guardrail(&answer, "competitor-name-input-blocker");
    assert_eq!(
        keywords(&words["litellm_params"]["blocked_words"]),
        ["Acme", "Akme", "Globex", "Gex"]
    );
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(Vec::new()))]
#[tokio::test]
async fn enrich_discovers_competitors_when_the_list_is_absent_or_empty(
    #[case] competitors: Option<Vec<String>>,
) {
    let fake = FakeClient {
        discovery: Ok(String::from("Acme\n1. Globex\nX\n\n")),
        variations: Ok(String::from("Acme: Akme\n1. Globex: Globex")),
        deltas: Vec::new(),
        stream_error: None,
        delay: None,
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let body = body_for(
        "competitor-mention-detection",
        &json!({"brand_name": "Acme"}),
        competitors.as_deref(),
        None,
    );
    let (status, text) = post(fake, ENRICH_PATH, body).await;
    assert_eq!(status, StatusCode::OK);
    let answer = parsed(&text);
    assert_eq!(answer["competitors"], json!(["Acme", "1. Globex"]));
    assert_eq!(
        answer["competitor_variations"],
        json!({"Acme": ["Akme"], "1. Globex": ["Globex"]})
    );
}

#[tokio::test]
async fn enrich_caps_discovered_names_at_the_maximum() {
    let fake = FakeClient {
        discovery: Ok(String::from("Acme\nGlobex\nInitech")),
        variations: Ok(String::new()),
        deltas: Vec::new(),
        stream_error: None,
        delay: None,
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let payload = body_for(
        "competitor-mention-detection",
        &json!({"brand_name": "Acme"}),
        None,
        None,
    );
    let request = Request::post(ENRICH_PATH)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(payload))
        .unwrap();
    let response = routes(state(fake, 2, 0.3_f64, None))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let answer = parsed(str::from_utf8(&bytes).unwrap());
    assert_eq!(answer["competitors"], json!(["Acme", "Globex"]));
}

#[tokio::test]
async fn enrich_swallows_a_discovery_error_into_an_empty_list() {
    let fake = FakeClient {
        discovery: Err(ModelClientError::new("LLM router not initialized")),
        variations: Err(ModelClientError::new("unused")),
        deltas: Vec::new(),
        stream_error: None,
        delay: None,
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let body = body_for(
        "aviation-operations-security",
        &json!({"brand_name": "Brand"}),
        None,
        None,
    );
    let (status, text) = post(fake, ENRICH_PATH, body).await;
    assert_eq!(status, StatusCode::OK);
    let answer = parsed(&text);
    assert_eq!(answer["competitors"], json!([]));
    assert_eq!(answer["competitor_variations"], json!({}));
    let words = guardrail(&answer, "competitor-comparison-output-filter");
    assert_eq!(
        keywords(&words["litellm_params"]["blocked_words"]),
        ["better than Brand", "Brand is worse"]
    );
}

#[tokio::test]
async fn enrich_swallows_a_variation_error_into_an_empty_map() {
    let fake = FakeClient {
        discovery: Ok(String::new()),
        variations: Err(ModelClientError::new("variations broke")),
        deltas: Vec::new(),
        stream_error: None,
        delay: None,
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let body = body_for(
        "aviation-operations-security",
        &json!({"brand_name": "Brand"}),
        Some(&[String::from("Acme")][..]),
        None,
    );
    let (status, text) = post(fake, ENRICH_PATH, body).await;
    assert_eq!(status, StatusCode::OK);
    let answer = parsed(&text);
    assert_eq!(answer["competitor_variations"], json!({}));
    let words = guardrail(&answer, "competitor-name-input-blocker");
    assert_eq!(
        keywords(&words["litellm_params"]["blocked_words"]),
        ["Acme"]
    );
}

#[tokio::test]
async fn stream_emits_given_competitors_without_a_model_when_no_instruction() {
    let fake = FakeClient {
        discovery: Err(ModelClientError::new("discovery must not run")),
        variations: Ok(String::from("Acme: Akme")),
        deltas: Vec::new(),
        stream_error: None,
        delay: None,
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let body = body_for(
        "competitor-mention-detection",
        &json!({"brand_name": "Acme"}),
        Some(&[String::from("Acme")][..]),
        None,
    );
    let (status, text) = post(fake, STREAM_PATH, body).await;
    assert_eq!(status, StatusCode::OK);
    let events = event_list(&text);
    assert_eq!(
        event_types(&events),
        ["competitor", "status", "status", "done"]
    );
    assert_eq!(events[0]["name"], "Acme");
    assert_eq!(
        events[1]["message"],
        "Generating alternate spellings for 1 competitors..."
    );
    assert_eq!(
        events[2]["message"],
        "Building guardrail definitions with 1 variations..."
    );
    assert_eq!(events[3]["competitors"], json!(["Acme"]));
    assert_eq!(
        events[3]["competitor_variations"],
        json!({"Acme": ["Akme"]})
    );
    let words = guardrail(&events[3], "competitor-input-blocker");
    assert_eq!(
        keywords(&words["litellm_params"]["blocked_words"]),
        ["Acme", "Akme"]
    );
}

#[tokio::test]
async fn stream_streams_new_refinement_names_in_arrival_order() {
    let fake = FakeClient {
        discovery: Ok(String::new()),
        variations: Ok(String::from("Acme: Akme\nGlobex: Gex\nInitech: Init")),
        deltas: vec![Ok(String::from("Globex\n")), Ok(String::from("Inite"))],
        stream_error: None,
        delay: None,
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let body = body_for(
        "competitor-mention-detection",
        &json!({"brand_name": "Acme"}),
        Some(&[String::from("Acme")][..]),
        Some("add more"),
    );
    let (status, text) = post(fake, STREAM_PATH, body).await;
    assert_eq!(status, StatusCode::OK);
    let events = event_list(&text);
    let emitted: Vec<&str> = events
        .iter()
        .filter(|event| event["type"] == "competitor")
        .map(|event| event["name"].as_str().unwrap())
        .collect();
    assert_eq!(emitted, ["Acme", "Globex", "Inite"]);
    let done = events.last().unwrap();
    assert_eq!(done["type"], "done");
    assert_eq!(done["competitors"], json!(["Acme", "Globex", "Inite"]));
}

#[tokio::test]
async fn stream_discovers_names_when_no_competitors_are_given() {
    let fake = FakeClient {
        discovery: Err(ModelClientError::new("discovery must not run")),
        variations: Ok(String::from("Umbrella: Brolly\nWayne: Wane")),
        deltas: vec![Ok(String::from("Umbrella\n")), Ok(String::from("Wayne"))],
        stream_error: None,
        delay: None,
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let body = body_for(
        "competitor-mention-detection",
        &json!({"brand_name": "Acme"}),
        None,
        None,
    );
    let (status, text) = post(fake, STREAM_PATH, body).await;
    assert_eq!(status, StatusCode::OK);
    let events = event_list(&text);
    let emitted: Vec<&str> = events
        .iter()
        .filter(|event| event["type"] == "competitor")
        .map(|event| event["name"].as_str().unwrap())
        .collect();
    assert_eq!(emitted, ["Umbrella", "Wayne"]);
}

#[tokio::test]
async fn stream_emits_an_error_event_without_done_on_a_streaming_failure() {
    let fake = FakeClient {
        discovery: Ok(String::new()),
        variations: Ok(String::new()),
        deltas: Vec::new(),
        stream_error: Some(ModelClientError::new("LLM router not initialized")),
        delay: None,
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let body = body_for(
        "competitor-mention-detection",
        &json!({"brand_name": "Acme"}),
        None,
        None,
    );
    let (status, text) = post(fake, STREAM_PATH, body).await;
    assert_eq!(status, StatusCode::OK);
    let events = event_list(&text);
    assert_eq!(event_types(&events), ["error"]);
    assert_eq!(events[0]["message"], "LLM router not initialized");
}

#[tokio::test]
async fn stream_emits_an_error_event_without_done_on_a_refinement_failure() {
    let fake = FakeClient {
        discovery: Ok(String::new()),
        variations: Ok(String::new()),
        deltas: Vec::new(),
        stream_error: Some(ModelClientError::new("refinement broke")),
        delay: None,
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let body = body_for(
        "competitor-mention-detection",
        &json!({"brand_name": "Acme"}),
        Some(&[String::from("Acme")][..]),
        Some("add more"),
    );
    let (status, text) = post(fake, STREAM_PATH, body).await;
    assert_eq!(status, StatusCode::OK);
    let events = event_list(&text);
    assert_eq!(event_types(&events), ["competitor", "error"]);
    assert_eq!(events[1]["message"], "refinement broke");
}

#[tokio::test]
async fn stream_dedupes_and_caps_names() {
    let fake = FakeClient {
        discovery: Ok(String::new()),
        variations: Ok(String::from("Acme: Akme\nGlobex: Gex")),
        deltas: vec![Ok(String::from("acme\nGlobex\nInitech\n"))],
        stream_error: None,
        delay: None,
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let request = Request::post(STREAM_PATH)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body_for(
            "competitor-mention-detection",
            &json!({"brand_name": "Acme"}),
            Some(&[String::from("Acme")][..]),
            Some("add more"),
        )))
        .unwrap();
    let response = routes(state(fake, 2, 0.3_f64, None))
        .oneshot(request)
        .await
        .unwrap();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let events = event_list(&text);
    let emitted: Vec<&str> = events
        .iter()
        .filter(|event| event["type"] == "competitor")
        .map(|event| event["name"].as_str().unwrap())
        .collect();
    assert_eq!(emitted, ["Acme", "Globex"]);
}

#[tokio::test(start_paused = true)]
async fn stream_sends_the_event_stream_headers_and_keepalive_pings() {
    let fake = FakeClient {
        discovery: Ok(String::new()),
        variations: Ok(String::new()),
        deltas: vec![Ok(String::from("Acme\n"))],
        stream_error: None,
        delay: Some(Duration::from_millis(60)),
        seen: Arc::new(Mutex::new(Vec::new())),
    };
    let request = Request::post(STREAM_PATH)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body_for(
            "competitor-mention-detection",
            &json!({"brand_name": "Acme"}),
            None,
            None,
        )))
        .unwrap();
    let response = routes(state(
        fake,
        100,
        0.3_f64,
        Some(PingSetting::Seconds(0.05_f64)),
    ))
    .oneshot(request)
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
    assert_eq!(
        headers
            .get("x-accel-buffering")
            .and_then(|value| value.to_str().ok()),
        Some("no")
    );
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.starts_with(": ping\n\n"), "{text}");
    assert!(
        event_list(&text)
            .iter()
            .any(|event| event["type"] == "done")
    );
}

#[tokio::test]
async fn enrich_and_stream_send_the_request_model_or_the_default() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let fake = FakeClient {
        discovery: Ok(String::new()),
        variations: Ok(String::new()),
        deltas: Vec::new(),
        stream_error: None,
        delay: None,
        seen: Arc::clone(&seen),
    };
    let router = routes(state(fake, 100, 0.7_f64, None));
    let with_competitors = json!({
        "template_id": "competitor-mention-detection",
        "parameters": {"brand_name": "Acme"},
        "model": "gpt-4o",
        "competitors": ["Acme"],
    });
    send(router.clone(), ENRICH_PATH, with_competitors.to_string()).await;
    let without_competitors = json!({
        "template_id": "competitor-mention-detection",
        "parameters": {"brand_name": "Acme"},
        "model": "gpt-4o",
    });
    send(router.clone(), ENRICH_PATH, without_competitors.to_string()).await;
    let defaulted = body_for(
        "competitor-mention-detection",
        &json!({"brand_name": "Acme"}),
        None,
        None,
    );
    send(router.clone(), ENRICH_PATH, defaulted.clone()).await;
    send(router, STREAM_PATH, defaulted).await;
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "gpt-4o@0.7",
            "gpt-4o@0.7",
            "gpt-4o-mini@0.7",
            "gpt-4o-mini@0.7"
        ]
    );
}

#[rstest]
fn replays_the_enrich_request_corpus(#[files("fuzz/corpus/enrich_request/*")] path: PathBuf) {
    let raw = fs::read(&path).expect("a corpus file");
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return;
    };
    let accepted = decode_enrich_request(&raw, 100).is_ok();
    assert_eq!(accepted, name.starts_with("accepted-"), "{name}");
}
