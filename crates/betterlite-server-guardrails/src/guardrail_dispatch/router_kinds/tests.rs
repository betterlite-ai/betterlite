#![cfg(test)]

use std::collections::BTreeMap;
use std::future::ready;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_judge::JudgeParams;
use betterlite_config::sections::guardrail_params::records::{
    GuardrailDefinitionLocation, GuardrailEventHooks,
};
use betterlite_guardrails::content_filter_inputs::images::{
    ImageDescriptionReply, ImageDescriptionRequest, ImageDescriptionResponse,
};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::router_kind_error::RouterKindError;
use betterlite_guardrails::guardrail_registry::error::RegistryError;
use betterlite_guardrails::judge::apply::LLMAsAJudgeGuardrail;
use betterlite_guardrails::judge::call::{
    JudgeCompletionRequest, JudgeCompletionResponse, JudgeReply,
};
use betterlite_guardrails::judge::config::{GuardrailEntry, LitellmParamsSource};
use betterlite_guardrails::judge::initialize::initialize_guardrail;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use rstest::rstest;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::completion::{GuardCompletion, RouterJudge};
use super::error::GuardCompletionError;
use crate::guardrail_dispatch::classes::GuardrailClasses;
use crate::guardrail_dispatch::collected::Collected;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::ports::ClassPorts;
use crate::guardrail_dispatch::stream::VendorStream;
use crate::guardrail_dispatch::tests::test_ports::ports;
use crate::guardrail_dispatch::tests::{install, row, runtime};
use crate::guardrail_dispatch::vendor_hook::VendorHook;
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};

const FILTER: &str = r#"{"guardrail":"litellm_content_filter","mode":"pre_call","image_model":"vision-model","blocked_words":[{"keyword":"forbidden","action":"BLOCK"}]}"#;
const JUDGE: &str = r#"{"guardrail":"llm_as_a_judge","mode":"post_call","default_on":true,"judge_model":"judge-model","criteria":[{"name":"Accuracy","description":"Is it accurate?","weight":100}],"overall_threshold":80"#;

type Outcome = Result<GuardrailApiInputs, GuardrailFailure>;

struct FakeRouter {
    router: bool,
    hands_off: bool,
    verdict: Result<JudgeCompletionResponse, GuardCompletionError>,
    description: ImageDescriptionResponse,
    judged: Mutex<Vec<JudgeCompletionRequest>>,
    described: Mutex<Vec<ImageDescriptionRequest>>,
}

impl GuardCompletion for FakeRouter {
    fn judge<'call>(
        &'call self,
        request: &'call JudgeCompletionRequest,
    ) -> BoxFuture<'call, Result<JudgeCompletionResponse, GuardCompletionError>> {
        self.judged.lock().unwrap().push(request.clone());
        Box::pin(ready(self.verdict.clone()))
    }

    fn describe_image<'call>(
        &'call self,
        request: &'call ImageDescriptionRequest,
    ) -> BoxFuture<'call, Result<ImageDescriptionResponse, GuardCompletionError>> {
        self.described.lock().unwrap().push(request.clone());
        Box::pin(ready(Ok(self.description.clone())))
    }

    fn has_router(&self) -> bool {
        if self.hands_off {
            // tokio refuses a nested block_on unless block_in_place handed the worker off
            Handle::current().block_on(ready(()));
        }
        self.router
    }
}

fn fake(
    router: bool,
    verdict: Result<JudgeCompletionResponse, GuardCompletionError>,
) -> Arc<FakeRouter> {
    Arc::new(FakeRouter {
        router,
        hands_off: false,
        verdict,
        description: ImageDescriptionResponse {
            choices: vec![ImageDescriptionReply {
                content: Some("a picture of something forbidden".to_owned()),
            }],
        },
        judged: Mutex::new(Vec::new()),
        described: Mutex::new(Vec::new()),
    })
}

fn verdict(score: u8) -> Result<JudgeCompletionResponse, GuardCompletionError> {
    let content = format!(
        r#"{{"verdicts":[{{"criterion_name":"Accuracy","score":{score},"reasoning":"ok","passed":true,"weight":100}}],"overall_score":{score}}}"#
    );
    Ok(JudgeCompletionResponse {
        choices: vec![JudgeReply {
            content: Some(content),
        }],
    })
}

fn filled(router: &Arc<FakeRouter>) -> ClassPorts {
    let settings = ports();
    let shared: Arc<dyn GuardCompletion> = Arc::<FakeRouter>::clone(router);
    settings
        .completion
        .set(shared)
        .unwrap_or_else(|_occupied| panic!("a fresh completion slot was occupied"));
    settings
}

async fn held(settings: ClassPorts, params: &str) -> (Arc<LiveGuardrail>, Arc<GuardrailBase>) {
    let (registry, store) = runtime(settings);
    install(&registry, "router", params).await;
    let classes = GuardrailClasses::new(registry, store);
    let callback = classes.selected("guard-router").await.unwrap();
    (Arc::clone(&callback.live), Arc::clone(&callback.base))
}

fn vendor(live: &LiveGuardrail) -> &dyn VendorHook {
    let LiveGuardrail::Vendor(hook) = live else {
        panic!("expected a vendor guardrail");
    };
    hook.as_ref()
}

fn inputs(json: &str) -> GuardrailApiInputs {
    serde_json::from_str(json).unwrap()
}

async fn applied(
    hook: &dyn VendorHook,
    sent: &str,
    input_type: GuardrailInputType,
) -> (Outcome, Object) {
    let mut data: Object =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"earlier question"}]}"#)
            .unwrap();
    let outcome = hook
        .apply_guardrail(inputs(sent), &mut data, input_type, None)
        .await;
    (outcome, data)
}

fn http_block(outcome: Outcome) -> (u16, IndexMap<String, GuardrailValue>) {
    let Err(GuardrailFailure::HttpObject { status, detail }) = outcome else {
        panic!("expected an HTTP block");
    };
    (status, detail)
}

fn metadata_field(data: &Object, name: &str) -> GuardrailValue {
    let Some(GuardrailValue::Object(metadata)) = data.get("metadata") else {
        panic!("the request carries no metadata");
    };
    metadata.get(name).cloned().unwrap_or(GuardrailValue::Null)
}

fn chunk(content: &str, finish_reason: &str) -> StreamItem {
    StreamItem::Json(
        serde_json::from_str(&format!(
            r#"{{"choices":[{{"index":0,"delta":{{"content":"{content}"}},"finish_reason":{finish_reason}}}]}}"#
        ))
        .unwrap(),
    )
}

fn delta_text(item: &StreamItem) -> String {
    let StreamItem::Json(GuardrailValue::Object(fields)) = item else {
        return String::new();
    };
    let Some(GuardrailValue::Array(choices)) = fields.get("choices") else {
        return String::new();
    };
    let Some(GuardrailValue::Object(choice)) = choices.first() else {
        return String::new();
    };
    let Some(GuardrailValue::Object(delta)) = choice.get("delta") else {
        return String::new();
    };
    match delta.get("content") {
        Some(GuardrailValue::Text(text)) => text.clone(),
        None | Some(_) => String::new(),
    }
}

async fn streamed(
    hook: &dyn VendorHook,
    items: Vec<StreamItem>,
) -> (Result<bool, GuardrailFailure>, Vec<StreamItem>, Object) {
    let key = BTreeMap::new();
    let mut data = Object::new();
    let (feed, input) = mpsc::channel(8);
    for item in items {
        feed.send(item).await.unwrap();
    }
    drop(feed);
    let (output, mut received) = mpsc::channel(8);
    let stream = VendorStream {
        key: &key,
        data: &mut data,
        input,
        output,
    };
    let outcome = hook
        .streaming_iterator(stream)
        .await
        .map(|handed| handed.is_none());
    let mut forwarded = Vec::new();
    while let Some(item) = received.recv().await {
        forwarded.push(item);
    }
    (outcome, forwarded, data)
}

#[tokio::test]
async fn router_content_filter_builds_as_its_litellm_class() {
    let (live, _base) = held(ports(), FILTER).await;
    let hook = vendor(&live);
    assert_eq!(hook.class_name(), "ContentFilterGuardrail");
    assert_eq!(
        hook.overrides(),
        HookOverrides {
            apply_guardrail: true,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: false,
                moderation: false,
            },
            post_call: PostCallHooks {
                success: false,
                failure: false,
            },
            headers: HeaderHooks {
                response_headers: false,
                accepts_call_info: false,
            },
            streaming: StreamingHooks {
                chunk: false,
                iterator: true,
            },
        }
    );
}

#[rstest]
#[case::blocked("this is forbidden", true)]
#[case::clean("this is fine", false)]
#[tokio::test]
async fn router_content_filter_applies_its_blocked_words(
    #[case] text: &str,
    #[case] blocked: bool,
) {
    let (live, _base) = held(ports(), FILTER).await;
    let sent = format!(r#"{{"texts":["{text}"]}}"#);
    let (outcome, _data) = applied(vendor(&live), &sent, GuardrailInputType::Request).await;
    if !blocked {
        assert_eq!(outcome.unwrap().texts, Some(vec![text.to_owned()]));
        return;
    }
    let (status, detail) = http_block(outcome);
    assert_eq!(status, 400);
    assert_eq!(
        detail.get("keyword"),
        Some(&GuardrailValue::Text("forbidden".to_owned()))
    );
}

#[tokio::test]
async fn router_content_filter_blocks_a_word_in_a_stream() {
    let (live, _base) = held(ports(), FILTER).await;
    let (outcome, _forwarded, _data) =
        streamed(vendor(&live), vec![chunk("this is forbidden", r#""stop""#)]).await;
    let Err(GuardrailFailure::HttpObject { status, detail }) = outcome else {
        panic!("expected the stream to be blocked");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail.get("keyword"),
        Some(&GuardrailValue::Text("forbidden".to_owned()))
    );
}

#[tokio::test]
async fn router_content_filter_streams_clean_chunks_and_bytes_in_order() {
    let (live, _base) = held(ports(), FILTER).await;
    let items = vec![
        chunk("hello ", "null"),
        StreamItem::Bytes(b"raw".to_vec()),
        chunk("world", r#""stop""#),
    ];
    let (outcome, forwarded, data) = streamed(vendor(&live), items).await;
    assert_eq!(outcome, Ok(true));
    assert_eq!(forwarded.len(), 3);
    assert_eq!(forwarded[1], StreamItem::Bytes(b"raw".to_vec()));
    let text: String = forwarded.iter().map(delta_text).collect();
    assert_eq!(text, "hello world");
    assert!(matches!(
        metadata_field(&data, "standard_logging_guardrail_information"),
        GuardrailValue::Array(records) if records.len() == 1
    ));
}

#[tokio::test]
async fn router_content_filter_describes_images_through_the_router() {
    let router = fake(true, verdict(100));
    let (live, _base) = held(filled(&router), FILTER).await;
    let sent = r#"{"texts":["a calm request"],"images":["https://example.test/cat.png"]}"#;
    let (outcome, _data) = applied(vendor(&live), sent, GuardrailInputType::Request).await;
    let described = router.described.lock().unwrap().clone();
    assert_eq!(
        described,
        vec![ImageDescriptionRequest {
            model: "vision-model".to_owned(),
            system_prompt: "Describe the image in detail.",
            image_url: "https://example.test/cat.png".to_owned(),
        }]
    );
    let (status, detail) = http_block(outcome);
    assert_eq!(status, 400);
    let Some(GuardrailValue::Text(error)) = detail.get("error") else {
        panic!("the block names no error");
    };
    assert!(error.ends_with("(Image description): a picture of something forbidden"));
}

#[rstest]
#[case::empty_slot(false)]
#[case::no_router(true)]
#[tokio::test]
async fn router_content_filter_skips_images_without_a_router(#[case] slotted: bool) {
    let router = fake(false, verdict(100));
    let settings = if slotted { filled(&router) } else { ports() };
    let (live, _base) = held(settings, FILTER).await;
    let sent = r#"{"texts":["still forbidden"],"images":["https://example.test/cat.png"]}"#;
    let (outcome, _data) = applied(vendor(&live), sent, GuardrailInputType::Request).await;
    assert!(router.described.lock().unwrap().is_empty());
    let (status, detail) = http_block(outcome);
    assert_eq!(status, 400);
    assert_eq!(
        detail.get("keyword"),
        Some(&GuardrailValue::Text("forbidden".to_owned()))
    );
}

#[tokio::test]
async fn router_judge_builds_as_its_litellm_class() {
    let router = fake(true, verdict(100));
    let (live, _base) = held(filled(&router), &format!("{JUDGE}}}")).await;
    let hook = vendor(&live);
    assert_eq!(hook.class_name(), "LLMAsAJudgeGuardrail");
    assert_eq!(
        hook.overrides(),
        HookOverrides {
            apply_guardrail: true,
            filter_listed_models: false,
            request: RequestHooks::default(),
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks::default(),
        }
    );
}

async fn judged_answer(router: &Arc<FakeRouter>, on_failure: &str) -> (Outcome, Object) {
    let params = format!(r#"{JUDGE},"on_failure":"{on_failure}"}}"#);
    let (live, _base) = held(filled(router), &params).await;
    applied(
        vendor(&live),
        r#"{"texts":["the answer"]}"#,
        GuardrailInputType::Response,
    )
    .await
}

fn record_field(data: &Object, name: &str) -> GuardrailValue {
    let GuardrailValue::Array(records) =
        metadata_field(data, "standard_logging_guardrail_information")
    else {
        panic!("the judge wrote no guardrail record");
    };
    let Some(GuardrailValue::Object(record)) = records.first() else {
        panic!("the record is not an object");
    };
    record.get(name).cloned().unwrap_or(GuardrailValue::Null)
}

fn text(value: &str) -> GuardrailValue {
    GuardrailValue::Text(value.to_owned())
}

#[tokio::test]
async fn router_judge_sends_its_verdict_request_through_the_slot() {
    let router = fake(true, verdict(90));
    let (outcome, data) = judged_answer(&router, "block").await;
    assert_eq!(outcome.unwrap().texts, Some(vec!["the answer".to_owned()]));
    let judged = router.judged.lock().unwrap().clone();
    assert_eq!(judged.len(), 1);
    assert_eq!(judged[0].model, "judge-model");
    assert_eq!(
        judged[0]
            .metadata
            .get("internal_call_origin")
            .map(String::as_str),
        Some("llm_as_a_judge_guardrail")
    );
    let prompt = &judged[0].messages[1].content;
    assert!(prompt.contains("USER: earlier question"));
    assert!(prompt.ends_with("the answer"));
    let GuardrailValue::Object(evaluation) = metadata_field(&data, "eval_information") else {
        panic!("the judge wrote no eval_information");
    };
    assert_eq!(
        evaluation.get("overall_score"),
        Some(&GuardrailValue::Decimal(90.0_f64))
    );
    assert_eq!(
        record_field(&data, "guardrail_provider"),
        text("llm_as_a_judge")
    );
    assert_eq!(record_field(&data, "guardrail_mode"), text("post_call"));
    assert_eq!(record_field(&data, "guardrail_status"), text("success"));
}

#[rstest]
#[case::below_threshold(79, true)]
#[case::at_threshold(80, false)]
#[case::above_threshold(81, false)]
#[tokio::test]
async fn router_judge_blocks_below_the_threshold(#[case] score: u8, #[case] blocked: bool) {
    let router = fake(true, verdict(score));
    let (outcome, _data) = judged_answer(&router, "block").await;
    if !blocked {
        assert_eq!(outcome.unwrap().texts, Some(vec!["the answer".to_owned()]));
        return;
    }
    let (status, detail) = http_block(outcome);
    assert_eq!(status, 422);
    assert_eq!(
        detail.keys().map(String::as_str).collect::<Vec<_>>(),
        ["error", "overall_score", "threshold", "verdicts"]
    );
    assert_eq!(
        detail.get("error"),
        Some(&text("LLM judge rejected response: score below threshold"))
    );
    assert_eq!(
        detail.get("overall_score"),
        Some(&GuardrailValue::Decimal(f64::from(score)))
    );
    assert_eq!(
        detail.get("threshold"),
        Some(&GuardrailValue::Decimal(80.0_f64))
    );
}

#[tokio::test]
async fn router_judge_reads_structured_messages_over_the_request() {
    let router = fake(true, verdict(100));
    let (live, _base) = held(filled(&router), &format!("{JUDGE}}}")).await;
    let sent = r#"{"texts":["the answer"],"structured_messages":[{"role":"user","content":"typed question"}]}"#;
    let (outcome, _data) = applied(vendor(&live), sent, GuardrailInputType::Response).await;
    assert_eq!(outcome.unwrap().texts, Some(vec!["the answer".to_owned()]));
    let judged = router.judged.lock().unwrap().clone();
    let prompt = &judged[0].messages[1].content;
    assert!(prompt.contains("USER: typed question"));
    assert!(!prompt.contains("earlier question"));
}

#[tokio::test]
async fn router_judge_logs_a_low_score_when_on_failure_is_log() {
    let router = fake(true, verdict(50));
    let (outcome, data) = judged_answer(&router, "log").await;
    assert_eq!(outcome.unwrap().texts, Some(vec!["the answer".to_owned()]));
    assert_eq!(
        record_field(&data, "guardrail_status"),
        text("guardrail_intervened")
    );
}

// LiteLLM fails open on a failed judge call whatever on_failure says; on_failure only acts on a low score
#[rstest]
#[case::block("block")]
#[case::log("log")]
#[tokio::test]
async fn router_judge_fails_open_when_the_call_fails(#[case] on_failure: &str) {
    let failure = GuardCompletionError::Failed {
        status_code: 503,
        message: "judge deployment down".to_owned(),
    };
    let router = fake(true, Err(failure));
    let (outcome, data) = judged_answer(&router, on_failure).await;
    assert_eq!(outcome.unwrap().texts, Some(vec!["the answer".to_owned()]));
    assert_eq!(router.judged.lock().unwrap().len(), 1);
    assert_eq!(
        metadata_field(&data, "eval_information"),
        GuardrailValue::Null
    );
    assert_eq!(
        record_field(&data, "guardrail_status"),
        text("guardrail_failed_to_respond")
    );
}

#[rstest]
#[case::lone_entry(r#"{"eval_name":"first"}"#, 2)]
#[case::list(r#"[{"eval_name":"first"},{"eval_name":"second"}]"#, 3)]
#[tokio::test]
async fn router_judge_appends_to_an_earlier_evaluation(
    #[case] earlier: &str,
    #[case] count: usize,
) {
    let router = fake(true, verdict(90));
    let (live, _base) = held(filled(&router), &format!("{JUDGE}}}")).await;
    let mut data: Object = serde_json::from_str(&format!(
        r#"{{"metadata":{{"eval_information":{earlier}}}}}"#
    ))
    .unwrap();
    let outcome = vendor(&live)
        .apply_guardrail(
            inputs(r#"{"texts":["the answer"]}"#),
            &mut data,
            GuardrailInputType::Response,
            None,
        )
        .await;
    assert_eq!(outcome.unwrap().texts, Some(vec!["the answer".to_owned()]));
    let GuardrailValue::Array(evaluations) = metadata_field(&data, "eval_information") else {
        panic!("the earlier evaluation was not kept");
    };
    assert_eq!(evaluations.len(), count);
    let Some(GuardrailValue::Object(second)) = evaluations.last() else {
        panic!("the new evaluation is not an object");
    };
    assert_eq!(
        second.get("eval_name"),
        Some(&GuardrailValue::Text("guard-router".to_owned()))
    );
}

fn logged(origin: &str) -> Object {
    serde_json::from_str(&format!(
        r#"{{"litellm_params":{{"metadata":{{"internal_call_origin":"{origin}"}}}}}}"#
    ))
    .unwrap()
}

#[rstest]
#[case::own_logged_call(GuardrailEventHooks::LoggingOnly, "llm_as_a_judge_guardrail", false)]
#[case::other_logged_call(GuardrailEventHooks::LoggingOnly, "someone_else", true)]
#[case::own_call_before_logging(GuardrailEventHooks::PostCall, "llm_as_a_judge_guardrail", true)]
#[tokio::test]
async fn router_judge_never_scores_its_own_logged_call(
    #[case] event: GuardrailEventHooks,
    #[case] origin: &str,
    #[case] runs: bool,
) {
    let router = fake(true, verdict(100));
    let (live, base) = held(filled(&router), &format!("{JUDGE}}}")).await;
    // with no event hook a default_on base runs on every event, so only the judge's own check can refuse
    let mut open = (*base).clone();
    open.settings.event_hook = None;
    assert_eq!(
        vendor(&live)
            .should_run_guardrail(&open, &logged(origin), event)
            .unwrap(),
        runs
    );
}

#[tokio::test]
async fn router_judge_build_stops_on_an_empty_slot() {
    let (registry, _store) = runtime(ports());
    let error = registry
        .handler()
        .write()
        .await
        .initialize_guardrail(
            row("router", &format!("{JUDGE}}}")),
            GuardrailDefinitionLocation::Config,
        )
        .unwrap_err();
    let RegistryError::Class(cause) = error else {
        panic!("expected a class build error");
    };
    assert!(!cause.skips_startup());
    let ClassBuildError::RouterKind(kind) = *cause else {
        panic!("expected a router kind error");
    };
    assert!(!kind.skips_startup());
    assert!(
        kind.to_string()
            .contains("guardrail guard-router needs the proxy router")
    );
    assert!(
        matches!(kind, RouterKindError::EmptySlot { guardrail } if guardrail == "guard-router")
    );
}

#[rstest]
#[case::missing_model(r#"{"guardrail":"llm_as_a_judge","mode":"post_call","criteria":[{"name":"A","description":"a","weight":100}]}"#)]
#[case::bad_weights(r#"{"guardrail":"llm_as_a_judge","mode":"post_call","judge_model":"judge-model","criteria":[{"name":"A","description":"a","weight":40}]}"#)]
#[tokio::test]
async fn router_judge_config_errors_skip_the_guardrail(#[case] params: &str) {
    let router = fake(true, verdict(100));
    let (registry, _store) = runtime(filled(&router));
    let error = registry
        .handler()
        .write()
        .await
        .initialize_guardrail(row("router", params), GuardrailDefinitionLocation::Config)
        .unwrap_err();
    let RegistryError::Class(cause) = error else {
        panic!("expected a class build error");
    };
    assert!(cause.skips_startup());
    let ClassBuildError::RouterKind(kind) = *cause else {
        panic!("expected a router kind error");
    };
    assert!(matches!(kind, RouterKindError::Judge(_)));
    assert!(kind.skips_startup());
}

#[rstest]
#[case::bad_regex(
    r#""patterns":[{"pattern_type":"regex","pattern":"(unclosed","action":"BLOCK"}]"#,
    false
)]
#[case::missing_regex(r#""patterns":[{"pattern_type":"regex","action":"BLOCK"}]"#, true)]
#[case::missing_words_file(r#""blocked_words_file":"target/no-such-blocked-words.yaml""#, false)]
#[tokio::test]
async fn router_content_filter_build_errors_follow_litellm_startup(
    #[case] fault: &str,
    #[case] skips: bool,
) {
    let (registry, _store) = runtime(ports());
    let params = format!(r#"{{"guardrail":"litellm_content_filter","mode":"pre_call",{fault}}}"#);
    let error = registry
        .handler()
        .write()
        .await
        .initialize_guardrail(row("router", &params), GuardrailDefinitionLocation::Config)
        .unwrap_err();
    let RegistryError::Class(cause) = error else {
        panic!("expected a class build error");
    };
    let ClassBuildError::RouterKind(kind) = *cause else {
        panic!("expected a router kind error");
    };
    assert!(matches!(kind, RouterKindError::ContentFilter(_)));
    assert_eq!(kind.skips_startup(), skips);
}

#[rstest]
#[case::content_filter(FILTER, true)]
#[case::judge(r#"{"guardrail":"llm_as_a_judge","mode":"post_call","judge_model":"judge-model","criteria":[{"name":"A","description":"a","weight":100}]}"#, true)]
#[case::custom_code(r#"{"guardrail":"custom_code","mode":"pre_call"}"#, false)]
#[tokio::test]
async fn router_kinds_leave_the_not_built_list(#[case] params: &str, #[case] built: bool) {
    let router = fake(true, verdict(100));
    let (registry, _store) = runtime(filled(&router));
    let outcome = registry
        .handler()
        .write()
        .await
        .initialize_guardrail(row("router", params), GuardrailDefinitionLocation::Config);
    let Err(error) = outcome else {
        assert!(built, "custom_code must still have no runtime");
        return;
    };
    assert!(!built, "the guardrail failed to build: {error}");
    let RegistryError::Class(cause) = error else {
        panic!("expected a class build error");
    };
    assert!(matches!(
        *cause,
        ClassBuildError::NotBuilt {
            kind: "custom_code"
        }
    ));
}

#[tokio::test]
async fn router_judge_records_the_mode_it_was_configured_with() {
    let router = fake(true, verdict(100));
    let params = JUDGE.replace(r#""mode":"post_call""#, r#""mode":"pre_call""#);
    let (live, _base) = held(filled(&router), &format!("{params}}}")).await;
    let (outcome, data) = applied(
        vendor(&live),
        r#"{"texts":["the question"]}"#,
        GuardrailInputType::Request,
    )
    .await;
    assert_eq!(
        outcome.unwrap().texts,
        Some(vec!["the question".to_owned()])
    );
    assert_eq!(router.judged.lock().unwrap().len(), 1);
    assert_eq!(record_field(&data, "guardrail_mode"), text("pre_call"));
}

#[test]
fn router_judge_hands_its_guard_to_the_collector() {
    let shared: Arc<dyn GuardCompletion> = fake(true, verdict(100));
    let mapping: Object = serde_json::from_str(
        r#"{"judge_model":"judge-model","criteria":[{"name":"A","description":"a","weight":100}]}"#,
    )
    .unwrap();
    let entry = GuardrailEntry {
        guardrail_name: Some("guard-router"),
        litellm_params: Some(LitellmParamsSource::Mapping(&mapping)),
    };
    let mut collected: Collected<LLMAsAJudgeGuardrail<GuardCompletionError>> = Collected(None);
    let guard = initialize_guardrail(
        &JudgeParams::default(),
        &entry,
        Arc::new(RouterJudge(shared)),
        &mut collected,
    )
    .unwrap();
    let Some(kept) = collected.0 else {
        panic!("the judge never reached the collector");
    };
    assert!(Arc::ptr_eq(&kept, &guard));
}

#[tokio::test]
async fn router_completion_slot_starts_empty_and_fills_through_the_classes() {
    let (registry, store) = runtime(ports());
    let classes = GuardrailClasses::new(Arc::clone(&registry), store);
    assert!(classes.completion().get().is_none());
    let shared: Arc<dyn GuardCompletion> = fake(true, verdict(100));
    classes
        .completion()
        .set(shared)
        .unwrap_or_else(|_occupied| panic!("a fresh completion slot was occupied"));
    install(&registry, "router", &format!("{JUDGE}}}")).await;
    let callback = classes.selected("guard-router").await.unwrap();
    assert_eq!(vendor(&callback.live).class_name(), "LLMAsAJudgeGuardrail");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn router_content_filter_builds_off_the_worker_on_a_multi_thread_runtime() {
    let mut router = fake(true, verdict(100));
    Arc::get_mut(&mut router).unwrap().hands_off = true;
    let (registry, store) = runtime(filled(&router));
    let classes = GuardrailClasses::new(Arc::clone(&registry), store);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { install(&registry, "router", FILTER).await });
    tasks.join_next().await.unwrap().unwrap();
    let callback = classes.selected("guard-router").await.unwrap();
    assert_eq!(
        vendor(&callback.live).class_name(),
        "ContentFilterGuardrail"
    );
}
