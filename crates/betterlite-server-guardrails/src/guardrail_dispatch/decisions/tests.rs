#![cfg(test)]

use std::error::Error;
use std::future::ready;
use std::io;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_core::api::decisions_send::format::DecisionsOutput;
use betterlite_guardrails::decision_model_guard::call::{DecisionCall, Decisions as _, Route};
use betterlite_guardrails::decision_model_guard::init::{DecisionModelArgs, StartError};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::callback::{
    CallbackScoping, CallbackSpec, GuardrailCallback,
};
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::hook_registry::kind::HookKind;
use betterlite_guardrails::hook_registry::spec::{HookSettings, HookSpec};
use betterlite_models::decisions::openai::{DecisionQuestion, DecisionResponse};
use betterlite_models::judge_primitives::target::JudgeVia;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use rstest::rstest;

use super::error::GuardDecisionsError;
use super::{DecisionsSlot, GuardDecisions, SlotDecisions};
use crate::guardrail_dispatch::classes::GuardrailClasses;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::ports::ClassPorts;
use crate::guardrail_dispatch::tests::test_ports::ports;
use crate::guardrail_dispatch::tests::{install, runtime};
use crate::guardrail_dispatch::vendor_hook::VendorHook;
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};

const DECISION: &str = r#"{"guardrail":"decision_model","mode":"pre_call","decision_model":"decider","checks":[{"name":"risk","instructions":"review"}]}"#;
const TIMED: &str = r#"{"guardrail":"decision_model","mode":"pre_call","decision_model":"decider","timeout":2.5,"checks":[{"name":"risk","instructions":"review"}]}"#;

type Outcome = Result<GuardrailApiInputs, GuardrailFailure>;

#[derive(Clone)]
enum Reply {
    Answer(Box<DecisionsOutput>),
    Fail,
}

struct RecordedCall {
    route: Route,
    model: String,
    input: String,
    questions: Vec<DecisionQuestion>,
    num_retries: u32,
    timeout: Option<f64>,
}

struct FakeDecisions {
    via: JudgeVia,
    reply: Reply,
    calls: Mutex<Vec<RecordedCall>>,
}

impl GuardDecisions for FakeDecisions {
    fn judge_target(&self, _model: &str) -> JudgeVia {
        self.via
    }

    fn decide<'call>(
        &'call self,
        call: DecisionCall<'call>,
    ) -> BoxFuture<'call, Result<DecisionsOutput, GuardDecisionsError>> {
        let DecisionCall {
            route,
            model,
            input,
            questions,
            num_retries,
            timeout,
        } = call;
        self.calls.lock().unwrap().push(RecordedCall {
            route,
            model: model.to_owned(),
            input: input.to_owned(),
            questions: questions.to_vec(),
            num_retries,
            timeout,
        });
        let outcome = match &self.reply {
            Reply::Answer(output) => Ok(output.as_ref().clone()),
            Reply::Fail => Err(GuardDecisionsError::Upstream {
                source: Box::new(io::Error::other("decisions upstream down")),
            }),
        };
        Box::pin(ready(outcome))
    }
}

fn fake(via: JudgeVia, reply: Reply) -> Arc<FakeDecisions> {
    Arc::new(FakeDecisions {
        via,
        reply,
        calls: Mutex::new(Vec::new()),
    })
}

fn fill(slot: &DecisionsSlot, decisions: &Arc<FakeDecisions>) {
    let shared: Arc<dyn GuardDecisions> = Arc::<FakeDecisions>::clone(decisions);
    slot.set(shared)
        .unwrap_or_else(|_occupied| panic!("a fresh decisions slot was occupied"));
}

fn response(probability: &str) -> DecisionsOutput {
    let body = format!(
        r#"{{"model":"decider","answers":[{{"type":"predicate","name":"risk","probability":{probability}}}],"usage":{{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}}"#
    );
    let parsed: DecisionResponse = serde_json::from_str(&body).unwrap();
    DecisionsOutput::OpenAi(parsed)
}

fn fallback_params(fallback: &str) -> String {
    format!(
        r#"{{"guardrail":"decision_model","mode":"pre_call","decision_model":"decider","unreachable_fallback":"{fallback}","checks":[{{"name":"risk","instructions":"review"}}]}}"#
    )
}

async fn held(settings: ClassPorts, params: &str) -> Arc<LiveGuardrail> {
    let (registry, store) = runtime(settings);
    install(&registry, "decisions", params).await;
    let classes = GuardrailClasses::new(registry, store);
    classes.live("decisions").await.unwrap()
}

fn vendor(live: &LiveGuardrail) -> &dyn VendorHook {
    let LiveGuardrail::Vendor(hook) = live else {
        panic!("expected a vendor guardrail");
    };
    hook.as_ref()
}

fn sent_inputs(text: &str) -> GuardrailApiInputs {
    serde_json::from_str(&format!(r#"{{"texts":["{text}"]}}"#)).unwrap()
}

async fn applied(
    hook: &dyn VendorHook,
    sent: &str,
    input_type: GuardrailInputType,
) -> (Outcome, Object) {
    let mut data: Object =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"hello"}]}"#).unwrap();
    let outcome = hook
        .apply_guardrail(sent_inputs(sent), &mut data, input_type, None)
        .await;
    (outcome, data)
}

fn http_block(outcome: Outcome) -> (u16, IndexMap<String, GuardrailValue>) {
    let Err(GuardrailFailure::HttpObject { status, detail }) = outcome else {
        panic!("expected an HTTP block");
    };
    (status, detail)
}

fn text(value: &str) -> GuardrailValue {
    GuardrailValue::Text(value.to_owned())
}

fn detail_keys(detail: &IndexMap<String, GuardrailValue>) -> Vec<&str> {
    detail.keys().map(String::as_str).collect()
}

fn assert_policy_block(outcome: Outcome) {
    let (status, detail) = http_block(outcome);
    assert_eq!(status, 400);
    assert_eq!(
        detail_keys(&detail),
        ["error", "guardrail_name", "flagged_checks"]
    );
    assert_eq!(
        detail.get("error"),
        Some(&text("Violated decision model guardrail policy"))
    );
    assert_eq!(detail.get("guardrail_name"), Some(&text("guard-decisions")));
    assert_eq!(
        detail.get("flagged_checks"),
        Some(&GuardrailValue::Array(vec![text("risk")]))
    );
}

fn assert_failed_to_respond(outcome: Outcome) {
    let (status, detail) = http_block(outcome);
    assert_eq!(status, 502);
    assert_eq!(detail_keys(&detail), ["error"]);
    assert_eq!(
        detail.get("error"),
        Some(&text("Decision model guardrail failed to respond"))
    );
}

fn assert_fallback(outcome: Outcome, allowed: bool, sent: &str) {
    if allowed {
        assert_eq!(outcome.unwrap().texts, Some(vec![sent.to_owned()]));
        return;
    }
    assert_failed_to_respond(outcome);
}

#[tokio::test]
async fn decision_model_builds_as_its_litellm_class() {
    let live = held(ports(), DECISION).await;
    let hook = vendor(&live);
    assert_eq!(hook.class_name(), "DecisionModelGuardrail");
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

#[tokio::test]
async fn decision_model_builds_on_an_empty_slot_and_reads_it_per_call() {
    let settings = ports();
    let slot = Arc::clone(&settings.decisions);
    let live = held(settings, DECISION).await;
    let (empty, _first_data) =
        applied(vendor(&live), "some content", GuardrailInputType::Request).await;
    assert_failed_to_respond(empty);
    let decisions = fake(JudgeVia::Router, Reply::Answer(Box::new(response("0.2"))));
    fill(slot.as_ref(), &decisions);
    let (next, _next_data) =
        applied(vendor(&live), "next content", GuardrailInputType::Request).await;
    assert_eq!(next.unwrap().texts, Some(vec!["next content".to_owned()]));
    assert_eq!(decisions.calls.lock().unwrap().len(), 1);
}

#[rstest]
#[case::flagged("0.9", true)]
#[case::unflagged("0.2", false)]
#[tokio::test]
async fn decision_model_blocks_a_flagged_check_and_passes_an_unflagged_one(
    #[case] probability: &str,
    #[case] blocked: bool,
) {
    let settings = ports();
    let slot = Arc::clone(&settings.decisions);
    let live = held(settings, DECISION).await;
    let decisions = fake(
        JudgeVia::Router,
        Reply::Answer(Box::new(response(probability))),
    );
    fill(slot.as_ref(), &decisions);
    let (outcome, _first_data) =
        applied(vendor(&live), "some content", GuardrailInputType::Request).await;
    if blocked {
        assert_policy_block(outcome);
    } else {
        assert_eq!(
            outcome.unwrap().texts,
            Some(vec!["some content".to_owned()])
        );
    }
}

#[tokio::test]
async fn decision_model_router_target_sends_route_router_without_retries_or_fallbacks() {
    let settings = ports();
    let slot = Arc::clone(&settings.decisions);
    let live = held(settings, TIMED).await;
    let decisions = fake(JudgeVia::Router, Reply::Answer(Box::new(response("0.2"))));
    fill(slot.as_ref(), &decisions);
    let (outcome, _first_data) =
        applied(vendor(&live), "some content", GuardrailInputType::Request).await;
    assert_eq!(
        outcome.unwrap().texts,
        Some(vec!["some content".to_owned()])
    );
    let recorded = decisions.calls.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    let call = &recorded[0];
    assert_eq!(call.route, Route::Router { fallbacks: [] });
    assert_eq!(call.model, "decider");
    assert_eq!(call.input, "some content");
    assert_eq!(call.num_retries, 0);
    assert_eq!(call.timeout, Some(2.5_f64));
    assert_eq!(
        serde_json::to_string(&call.questions).unwrap(),
        r#"[{"type":"predicate","name":"risk","instructions":"review"}]"#
    );
}

#[rstest]
#[case::sdk(JudgeVia::Sdk)]
#[case::nothing(JudgeVia::Nothing)]
#[tokio::test]
async fn decision_model_sdk_target_sends_route_sdk(#[case] via: JudgeVia) {
    let settings = ports();
    let slot = Arc::clone(&settings.decisions);
    let live = held(settings, DECISION).await;
    let decisions = fake(via, Reply::Answer(Box::new(response("0.2"))));
    fill(slot.as_ref(), &decisions);
    let (outcome, _first_data) =
        applied(vendor(&live), "some content", GuardrailInputType::Request).await;
    assert_eq!(
        outcome.unwrap().texts,
        Some(vec!["some content".to_owned()])
    );
    let recorded = decisions.calls.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].route, Route::Sdk);
    assert_eq!(recorded[0].model, "decider");
    assert_eq!(recorded[0].timeout, None);
}

#[rstest]
#[case::fail_closed("fail_closed", false)]
#[case::fail_open("fail_open", true)]
#[tokio::test]
async fn decision_model_empty_slot_uses_unreachable_fallback(
    #[case] fallback: &str,
    #[case] allowed: bool,
) {
    let live = held(ports(), &fallback_params(fallback)).await;
    let (outcome, _first_data) =
        applied(vendor(&live), "some content", GuardrailInputType::Request).await;
    assert_fallback(outcome, allowed, "some content");
}

#[rstest]
#[case::fail_closed("fail_closed", false)]
#[case::fail_open("fail_open", true)]
#[tokio::test]
async fn decision_model_upstream_failure_uses_unreachable_fallback(
    #[case] fallback: &str,
    #[case] allowed: bool,
) {
    let settings = ports();
    let slot = Arc::clone(&settings.decisions);
    let live = held(settings, &fallback_params(fallback)).await;
    let decisions = fake(JudgeVia::Sdk, Reply::Fail);
    fill(slot.as_ref(), &decisions);
    let (outcome, _first_data) =
        applied(vendor(&live), "some content", GuardrailInputType::Request).await;
    assert_eq!(decisions.calls.lock().unwrap().len(), 1);
    assert_fallback(outcome, allowed, "some content");
}

#[tokio::test]
async fn decision_model_classes_expose_the_slot_a_built_guardrail_reads() {
    let (registry, store) = runtime(ports());
    let classes = GuardrailClasses::new(Arc::clone(&registry), store);
    assert!(classes.decisions().get().is_none());
    let decisions = fake(JudgeVia::Router, Reply::Answer(Box::new(response("0.2"))));
    fill(classes.decisions(), &decisions);
    install(&registry, "decisions", DECISION).await;
    let live = classes.live("decisions").await.unwrap();
    let (outcome, _first_data) =
        applied(vendor(&live), "some content", GuardrailInputType::Request).await;
    assert_eq!(
        outcome.unwrap().texts,
        Some(vec!["some content".to_owned()])
    );
    assert_eq!(decisions.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn decision_model_build_error_skips_startup() {
    let checks = serde_json::from_str(r#"[{"name":"risk","instructions":"review"}]"#).unwrap();
    let mut args = DecisionModelArgs::new("guard-decisions", "decider", checks).unwrap();
    args.decision_model.clear();
    let config = HookSettings {
        guardrail_name: "guard-decisions".to_owned(),
        event_hook: LitellmParamsMode::One("pre_call".to_owned()),
        default_on: false,
        timeout: None,
    };
    let spec = HookSpec::new(&config, HookKind::DecisionModel(Box::new(args)));
    let callback = GuardrailCallback {
        base: GuardrailBase::new(spec.settings(), true).unwrap(),
        spec: CallbackSpec::Hook(Box::new(spec)),
        scoping: CallbackScoping::default(),
    };
    let settings = ports();
    let Err(error) = LiveGuardrail::build(&callback, &settings).await else {
        panic!("expected the decision model build to fail");
    };
    assert!(error.skips_startup());
    assert!(matches!(
        error,
        ClassBuildError::DecisionModel(StartError::MissingModel)
    ));
}

#[test]
fn decision_model_slot_decisions_answers_nothing_on_an_empty_slot() {
    let slot = Arc::new(DecisionsSlot::new());
    let calls = SlotDecisions(Arc::clone(&slot));
    assert_eq!(calls.judge_target("decider"), JudgeVia::Nothing);
}

#[tokio::test]
async fn decision_model_slot_decisions_answers_unfilled_on_an_empty_slot() {
    let slot = Arc::new(DecisionsSlot::new());
    let calls = SlotDecisions(Arc::clone(&slot));
    let request = DecisionCall {
        route: Route::Sdk,
        model: "decider",
        input: "some content",
        questions: &[],
        num_retries: 0,
        timeout: None,
    };
    let error = calls.decide(request).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "no decisions client is installed; the server fills it at start"
    );
    assert!(matches!(error, GuardDecisionsError::Unfilled));
}

#[tokio::test]
async fn decision_model_slot_decisions_answers_the_filled_client() {
    let slot = Arc::new(DecisionsSlot::new());
    let decisions = fake(JudgeVia::Router, Reply::Answer(Box::new(response("0.2"))));
    fill(slot.as_ref(), &decisions);
    let calls = SlotDecisions(Arc::clone(&slot));
    assert_eq!(calls.judge_target("decider"), JudgeVia::Router);
    let request = DecisionCall {
        route: Route::Router { fallbacks: [] },
        model: "decider",
        input: "some content",
        questions: &[],
        num_retries: 0,
        timeout: Some(2.5_f64),
    };
    let output = calls.decide(request).await.unwrap();
    assert!(matches!(output, DecisionsOutput::OpenAi(_)));
    let seen = decisions.calls.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].route, Route::Router { fallbacks: [] });
    assert_eq!(seen[0].num_retries, 0);
    assert_eq!(seen[0].timeout, Some(2.5_f64));
}

#[test]
fn decision_model_upstream_error_keeps_its_cause() {
    let error = GuardDecisionsError::Upstream {
        source: Box::new(io::Error::other("router down")),
    };
    assert_eq!(error.to_string(), "decisions client error: router down");
    let source = Error::source(&error).expect("the cause is exposed");
    assert_eq!(source.to_string(), "router down");
}
