#![cfg(test)]

use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::event::GuardrailRequestSnapshot;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use super::support::{
    Fixture, call_details, chat_response, count, event, event_with_snapshot, first_message_text,
    guardrail_metadata, job, loaded, messages, number, payload, request_metadata, success_call,
};
use crate::shadow_eval_logger::logger::SHADOW_EVAL_CALLBACK_NAME;

fn fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture
        .jobs
        .set(loaded(("key", "key-hash"), vec![job("job-1", &["arm-a"])]));
    fixture
}

async fn run_chat(fixture: &Fixture, metadata: IndexMap<String, Json>, redacted: bool) {
    let mut call = success_call(call_details(metadata), chat_response("4"));
    call.message_logging_redacted = redacted;
    fixture.run(event(payload()), call).await;
    fixture.finish().await;
}

fn snapshot_body(text: &str) -> IndexMap<String, Json> {
    IndexMap::from([
        ("model".to_owned(), Json::Text("claude-3".to_owned())),
        ("max_tokens".to_owned(), Json::Number(number(32))),
        ("messages".to_owned(), messages(text)),
    ])
}

#[rstest]
#[case::a_truthy_text_origin(Some(Json::Text("completion".to_owned())), false)]
#[case::a_true_origin(Some(Json::Bool(true)), false)]
#[case::a_non_empty_list_origin(Some(Json::List(vec![Json::Bool(false)])), false)]
#[case::an_empty_text_origin(Some(Json::Text(String::new())), true)]
#[case::a_false_origin(Some(Json::Bool(false)), true)]
#[case::a_null_origin(Some(Json::Null), true)]
#[case::a_zero_origin(Some(Json::Number(number(0))), true)]
#[case::an_empty_list_origin(Some(Json::List(Vec::new())), true)]
#[case::no_origin(None, true)]
#[tokio::test]
async fn internal_call_origin_gate_skips_only_a_truthy_origin(
    #[case] origin: Option<Json>,
    #[case] proceeds: bool,
) {
    let fixture = fixture();
    let mut metadata = request_metadata();
    if let Some(origin_value) = origin {
        metadata.insert("internal_call_origin".to_owned(), origin_value);
    }
    run_chat(&fixture, metadata, false).await;
    assert_eq!(fixture.jobs.reads(), count(proceeds));
    assert_eq!(fixture.evaluation.calls().len(), count(proceeds));
}

#[tokio::test]
async fn a_redacted_request_is_skipped_before_the_job_read() {
    let fixture = fixture();
    run_chat(&fixture, request_metadata(), true).await;
    assert_eq!(fixture.jobs.reads(), 0);
    assert!(fixture.funnel.events().is_empty());
    assert!(fixture.evaluation.calls().is_empty());
}

#[rstest]
#[case::no_identity(None, None, None)]
#[case::an_empty_key(Some(""), None, None)]
#[case::an_empty_team(None, Some(""), None)]
#[case::an_empty_user(None, None, Some(""))]
#[tokio::test]
async fn a_request_without_a_usable_identity_skips_before_the_job_read(
    #[case] key: Option<&str>,
    #[case] team: Option<&str>,
    #[case] user: Option<&str>,
) {
    let fixture = fixture();
    let mut identity = payload();
    identity.metadata.user_api_key_hash = key.map(str::to_owned);
    identity.metadata.user_api_key_team_id = team.map(str::to_owned);
    identity.metadata.user_api_key_user_id = user.map(str::to_owned);
    fixture
        .run(
            event(identity),
            success_call(call_details(request_metadata()), chat_response("4")),
        )
        .await;
    fixture.finish().await;
    assert_eq!(fixture.jobs.reads(), 0);
}

#[tokio::test]
async fn an_empty_request_id_skips_before_the_job_read() {
    let fixture = fixture();
    let mut identity = payload();
    identity.id = String::new();
    fixture
        .run(
            event(identity),
            success_call(call_details(request_metadata()), chat_response("4")),
        )
        .await;
    fixture.finish().await;
    assert_eq!(fixture.jobs.reads(), 0);
}

#[rstest]
#[case::an_unknown_type("embeddings")]
#[case::an_empty_type("")]
#[case::an_unsupported_type("image_generation")]
#[tokio::test]
async fn a_call_type_outside_the_surface_table_skips_before_the_job_read(#[case] call_type: &str) {
    let fixture = fixture();
    let mut request = payload();
    request.call_type = call_type.to_owned();
    fixture
        .run(
            event(request),
            success_call(call_details(request_metadata()), chat_response("4")),
        )
        .await;
    fixture.finish().await;
    assert_eq!(fixture.jobs.reads(), 0);
}

#[tokio::test]
async fn a_mutating_guardrail_without_a_snapshot_skips_a_wire_surface() {
    let fixture = fixture();
    let mut request = payload();
    request.call_type = "anthropic_messages".to_owned();
    fixture
        .run(
            event(request),
            success_call(
                call_details(guardrail_metadata("pre_call")),
                chat_response("4"),
            ),
        )
        .await;
    fixture.finish().await;
    assert_eq!(fixture.jobs.reads(), 0);
    assert!(fixture.funnel.events().is_empty());
}

#[tokio::test]
async fn a_snapshot_with_a_stale_fingerprint_skips_a_wire_surface() {
    let fixture = fixture();
    let captured = guardrail_metadata("pre_call");
    let body = snapshot_body("from the snapshot");
    let snapshot = GuardrailRequestSnapshot::capture(&body, &captured).unwrap();
    let mut current = guardrail_metadata("pre_call");
    // the fingerprint covers only the guardrail entries, so a changed entry makes the captured snapshot stale
    current.insert(
        "standard_logging_guardrail_information".to_owned(),
        Json::List(vec![Json::Object(IndexMap::from([
            (
                "guardrail_mode".to_owned(),
                Json::Text("pre_call".to_owned()),
            ),
            ("guardrail_name".to_owned(), Json::Text("other".to_owned())),
        ]))]),
    );
    let mut request = payload();
    request.call_type = "anthropic_messages".to_owned();
    fixture
        .run(
            event_with_snapshot(request, Some(snapshot)),
            success_call(call_details(current), chat_response("4")),
        )
        .await;
    fixture.finish().await;
    assert_eq!(fixture.jobs.reads(), 0);
    assert!(fixture.funnel.events().is_empty());
}

#[tokio::test]
async fn a_current_snapshot_replaces_the_logged_kwargs_for_a_wire_surface() {
    let fixture = fixture();
    let metadata = guardrail_metadata("pre_call");
    let body = snapshot_body("from the snapshot");
    let snapshot = GuardrailRequestSnapshot::capture(&body, &metadata).unwrap();
    let mut request = payload();
    request.call_type = "anthropic_messages".to_owned();
    fixture
        .run(
            event_with_snapshot(request, Some(snapshot)),
            success_call(call_details(metadata), chat_response("4")),
        )
        .await;
    fixture.finish().await;
    let calls = fixture.evaluation.calls();
    assert_eq!(first_message_text(&calls[0].messages), "from the snapshot");
}

#[tokio::test]
async fn a_read_only_guardrail_keeps_the_logged_kwargs_for_a_wire_surface() {
    let fixture = fixture();
    let mut request = payload();
    request.call_type = "anthropic_messages".to_owned();
    fixture
        .run(
            event(request),
            success_call(
                call_details(guardrail_metadata("during_call")),
                chat_response("4"),
            ),
        )
        .await;
    fixture.finish().await;
    let calls = fixture.evaluation.calls();
    assert_eq!(first_message_text(&calls[0].messages), "what is 2+2?");
}

#[tokio::test]
async fn a_chat_surface_keeps_the_logged_kwargs_even_with_a_snapshot() {
    let fixture = fixture();
    let metadata = guardrail_metadata("pre_call");
    let body = snapshot_body("from the snapshot");
    let snapshot = GuardrailRequestSnapshot::capture(&body, &metadata).unwrap();
    fixture
        .run(
            event_with_snapshot(payload(), Some(snapshot)),
            success_call(call_details(metadata), chat_response("4")),
        )
        .await;
    fixture.finish().await;
    let calls = fixture.evaluation.calls();
    assert_eq!(first_message_text(&calls[0].messages), "what is 2+2?");
}

#[rstest]
#[case::a_text_params(Json::Text("oops".to_owned()))]
#[case::a_list_params(Json::List(Vec::new()))]
#[case::a_number_params(Json::Number(number(1)))]
#[tokio::test]
async fn a_malformed_litellm_params_is_swallowed_without_a_job_read(#[case] params: Json) {
    let fixture = fixture();
    let mut details = call_details(request_metadata());
    details.insert("litellm_params".to_owned(), params);
    fixture
        .run(event(payload()), success_call(details, chat_response("4")))
        .await;
    fixture.finish().await;
    assert_eq!(fixture.jobs.reads(), 0);
}

#[tokio::test]
async fn a_malformed_metadata_bucket_is_swallowed_without_a_job_read() {
    let fixture = fixture();
    let params = IndexMap::from([("metadata".to_owned(), Json::Text("oops".to_owned()))]);
    let details = IndexMap::from([
        ("model".to_owned(), Json::Text("gpt-4o".to_owned())),
        ("messages".to_owned(), messages("what is 2+2?")),
        ("litellm_params".to_owned(), Json::Object(params)),
    ]);
    fixture
        .run(event(payload()), success_call(details, chat_response("4")))
        .await;
    fixture.finish().await;
    assert_eq!(fixture.jobs.reads(), 0);
}

#[tokio::test]
async fn an_absent_litellm_params_reads_as_empty_request_metadata() {
    let fixture = fixture();
    let details = IndexMap::from([
        ("model".to_owned(), Json::Text("gpt-4o".to_owned())),
        ("messages".to_owned(), messages("what is 2+2?")),
    ]);
    fixture
        .run(event(payload()), success_call(details, chat_response("4")))
        .await;
    fixture.finish().await;
    assert_eq!(fixture.jobs.reads(), 1);
    assert_eq!(fixture.evaluation.calls().len(), 1);
}

// the delivery loop builds a SuccessCall for a logger that asks for one; no-log requests never reach this logger
#[test]
fn the_logger_reads_call_details_and_keeps_an_external_callback_name() {
    let fixture = Fixture::new();
    assert_eq!(fixture.logger.callback_name(), SHADOW_EVAL_CALLBACK_NAME);
    assert!(!fixture.logger.callback_name().contains("_PROXY_"));
    assert!(fixture.logger.reads_call_details());
}
