use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailMessage;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_translation::BaseTranslation as _;
use betterlite_policy::pipeline::PipelineMode;
use rstest::rstest;

use crate::guardrail_dispatch::ports::CallerToolCalls as _;
use crate::guardrail_dispatch::tests::test_ports::{
    KeyedToolCalls, keyed_store, store_lookup_call, tenant_key,
};
use crate::guardrails::pipeline_executor::executor::translation::NoEndpointTranslation;
use crate::guardrails::pipeline_executor::executor::{ExecuteSteps, PipelineExecutor};
use crate::guardrails::pipeline_executor::hooks::{
    PipelineGuardrail, RegisteredEntry, RegisteredGuardrails,
};
use crate::guardrails::pipeline_executor::tests::support::{
    FakeGuardrail as PipelineFake, FakeOwnHooks, record_applied, step,
};
use crate::guardrails::unified_guardrail::hooks::{GuardrailSkipDefaults, HookRequest, InputCall};
use crate::guardrails::unified_guardrail::tests::support::{
    FakeGuardrail, NAME, SpanLog, hooked, hooks, object, principal, registry, to_run,
};

// the output of the stored call_1 and a user turn, so the scan has a text to send
const FOLLOW_UP: &str = r#"{"model": "m", "input": [{"type": "function_call_output", "call_id": "call_1", "output": "the tool output"}, {"role": "user", "content": "and now?"}]}"#;

// key sk-a stored call_1, so its scan opens on the replayed assistant call
const REPLAYED: &[&str] = &["assistant", "tool", "user"];

// any other key reads its own view, where call_1 was never stored
const NOT_REPLAYED: &[&str] = &["tool", "user"];

fn roles(messages: &[GuardrailMessage]) -> Vec<&str> {
    messages
        .iter()
        .map(|message| message.role.as_str())
        .collect()
}

// a store where only key sk-a has stored call_1
fn seeded_store() -> Arc<KeyedToolCalls> {
    let port = keyed_store();
    store_lookup_call(&port.for_key(Some(&tenant_key("sk-a"))));
    port
}

// a pipeline whose one step is a recording guardrail that runs on pre_call, through the unified hooks
fn pipeline_over(fake: &Arc<PipelineFake>, spans: &Arc<SpanLog>) -> PipelineExecutor {
    let entry: Arc<dyn PipelineGuardrail> = Arc::<PipelineFake>::clone(fake);
    PipelineExecutor {
        lookup: Arc::new(RegisteredGuardrails(vec![RegisteredEntry(entry)])),
        unified: Arc::new(hooks(spans, GuardrailSkipDefaults::default())),
        own_hooks: Arc::new(FakeOwnHooks::default()),
        pre_call_token: PreCallToken("tok".to_owned()),
        record_applied,
    }
}

#[rstest]
#[case::own_key("sk-a", REPLAYED)]
#[case::other_key("sk-b", NOT_REPLAYED)]
#[tokio::test]
async fn caller_view_pre_call_replays_only_the_callers_own_call(
    #[case] secret: &str,
    #[case] expected: &[&str],
) {
    let port = seeded_store();
    let unified = hooks(
        &Arc::new(SpanLog::default()),
        GuardrailSkipDefaults::default(),
    );
    let guardrail = FakeGuardrail::masking();
    let run = to_run(&guardrail, hooked("pre_call"));
    let (user, caller) = (BTreeMap::new(), principal());
    let mut data = object(FOLLOW_UP);
    let request = HookRequest {
        data: &mut data,
        user_api_key_dict: &user,
        principal: &caller,
        tool_calls: port.for_key(Some(&tenant_key(secret))),
        logging_obj: None,
        logging_call_type: None,
    };
    unified
        .pre_call(InputCall {
            guardrail: Some(&run),
            request,
            call_type: HookCallType::Known(CallType::Aresponses),
        })
        .await
        .unwrap();
    let seen = guardrail.seen();
    assert_eq!(seen.len(), 1);
    let messages = seen[0]
        .inputs
        .structured_messages
        .clone()
        .unwrap_or_default();
    assert_eq!(roles(&messages), expected);
}

#[rstest]
#[case::own_key("sk-a", REPLAYED)]
#[case::other_key("sk-b", NOT_REPLAYED)]
#[tokio::test]
async fn caller_view_pipeline_step_replays_only_the_callers_own_call(
    #[case] secret: &str,
    #[case] expected: &[&str],
) {
    let port = seeded_store();
    let mut recording = PipelineFake::new(NAME, true);
    recording.base = Arc::new(GuardrailBase {
        settings: hooked("pre_call"),
        mode: None,
    });
    let fake = Arc::new(recording);
    let executor = pipeline_over(&fake, &Arc::new(SpanLog::default()));
    let (caller, steps) = (principal(), [step(NAME)]);
    let mut data = object(FOLLOW_UP);
    let view = port.for_key(Some(&tenant_key(secret)));
    executor
        .execute_steps::<NoEndpointTranslation>(ExecuteSteps {
            steps: &steps,
            mode: PipelineMode::PreCall,
            data: &mut data,
            user_api_key_dict: &caller,
            tool_calls: &view,
            call_type: "aresponses",
            policy_name: "policy",
            raw_request_snapshot: None,
            streaming_chunks: None,
            endpoint_translation: None,
        })
        .await
        .unwrap();
    let seen = fake.seen.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(seen.len(), 1);
    let messages = seen[0].structured_messages.clone().unwrap_or_default();
    assert_eq!(roles(&messages), expected);
}

#[test]
fn caller_view_structured_messages_answer_the_callers_replayed_call() {
    let port = seeded_store();
    let built = registry();
    let entry = built.get(CallType::Aresponses).unwrap();
    let data = object(FOLLOW_UP);
    let for_a = entry
        .translation
        .get_structured_messages(&data, &port.for_key(Some(&tenant_key("sk-a"))))
        .unwrap();
    let for_b = entry
        .translation
        .get_structured_messages(&data, &port.for_key(Some(&tenant_key("sk-b"))))
        .unwrap();
    assert_eq!(roles(&for_a), REPLAYED);
    assert!(for_a[0].extra.contains_key("tool_calls"));
    assert_eq!(roles(&for_b), NOT_REPLAYED);
}
