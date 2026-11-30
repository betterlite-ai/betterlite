use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_policy::pipeline::PipelineMode;

use super::support::{Run, map, pipeline_execution, run, value};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pipeline_executor::data::RECORDS_KEY;
use crate::guardrails::pipeline_executor::hooks::PipelineGuardrail;
use crate::guardrails::pipeline_executor::tests::support::{
    FakeFlag, FakeGuardrail, FakeOwnHooks, FakeUnifiedHooks, Harness, PostScript, PreScript,
    guardrail, object, text,
};

const PRE_CALL_POLICY: &str = r#"{"model":"gpt","metadata":{"_guardrail_pipelines":[["policy",{"mode":"pre_call","steps":[{"guardrail":"pii"}]}]]}}"#;
const POST_CALL_POLICY: &str = r#"{"model":"gpt","metadata":{"_guardrail_pipelines":[["policy",{"mode":"post_call","steps":[{"guardrail":"pii"}]}]]}}"#;

fn pre_call(response: Option<&JsonValue>) -> Run<'_> {
    Run {
        mode: PipelineMode::PreCall,
        response,
        snapshot: None,
    }
}

fn post_call(response: &JsonValue) -> Run<'_> {
    Run {
        mode: PipelineMode::PostCall,
        response: Some(response),
        snapshot: None,
    }
}

#[tokio::test]
async fn run_no_pipelines_returns_none_and_keeps_the_data() {
    let harness = Harness::new(
        Vec::new(),
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let execution = pipeline_execution(harness.executor());
    let mut data = map(r#"{"model":"gpt"}"#);
    let outcome = run(&execution, &mut data, &pre_call(None)).await.unwrap();
    assert_eq!(outcome, None);
    assert_eq!(data, map(r#"{"model":"gpt"}"#));
}

#[tokio::test]
async fn run_skips_pipelines_of_another_mode() {
    let harness = Harness::new(
        Vec::new(),
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let execution = pipeline_execution(harness.executor());
    let mut data = map(POST_CALL_POLICY);
    let outcome = run(&execution, &mut data, &pre_call(None)).await.unwrap();
    assert_eq!(outcome, None);
    assert_eq!(data, map(POST_CALL_POLICY));
    assert!(harness.own.pre_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn run_chains_a_replacement_response_across_two_post_call_pipelines() {
    let harness = Harness::new(
        vec![guardrail("first", true), guardrail("second", false)],
        FakeOwnHooks::with_pre(
            PreScript::Unchanged,
            PostScript::Replace(object(vec![("stage", text("two"))])),
        ),
        FakeUnifiedHooks::with_answers(None, None, Some(object(vec![("stage", text("one"))]))),
    );
    let execution = pipeline_execution(harness.executor());
    let mut data = map(
        r#"{"model":"gpt","metadata":{"_guardrail_pipelines":[["policy-one",{"mode":"post_call","steps":[{"guardrail":"first"}]}],["policy-two",{"mode":"post_call","steps":[{"guardrail":"second"}]}]]}}"#,
    );
    let original = value(r#"{"stage":"original"}"#);
    let outcome = run(&execution, &mut data, &post_call(&original))
        .await
        .unwrap();
    assert_eq!(outcome, Some(value(r#"{"stage":"two"}"#)));
    let unified_posts = harness.unified.post_calls.lock().unwrap();
    assert_eq!(
        unified_posts[0].body,
        object(vec![("stage", text("original"))])
    );
    drop(unified_posts);
    let own_posts = harness.own.post_calls.lock().unwrap();
    assert_eq!(own_posts.len(), 1);
    assert_eq!(
        own_posts[0].response,
        Some(object(vec![("stage", text("one"))]))
    );
}

#[tokio::test]
async fn run_returns_none_when_the_response_is_unchanged() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let execution = pipeline_execution(harness.executor());
    let mut data = map(POST_CALL_POLICY);
    let original = value(r#"{"id":"chatcmpl-1"}"#);
    let outcome = run(&execution, &mut data, &post_call(&original))
        .await
        .unwrap();
    assert_eq!(outcome, None);
    assert_eq!(data, map(POST_CALL_POLICY));
    assert_eq!(harness.own.post_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn run_pre_call_never_adopts_a_response_from_the_modified_data() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::with_pre(PreScript::ReturnData, PostScript::Nothing),
        FakeUnifiedHooks::default(),
    );
    let execution = pipeline_execution(harness.executor());
    let mut data = map(
        r#"{"model":"gpt","response":{"stage":"request"},"metadata":{"_guardrail_pipelines":[["policy",{"mode":"pre_call","steps":[{"guardrail":"pii","pass_data":true}]}]]}}"#,
    );
    let outcome = run(&execution, &mut data, &pre_call(None)).await.unwrap();
    assert_eq!(outcome, None);
    assert_eq!(data.get("response"), Some(&value(r#"{"stage":"request"}"#)));
    assert_eq!(
        data.get("hook_data").and_then(JsonValue::as_bool),
        Some(true)
    );
}

#[tokio::test]
async fn run_passes_the_raw_snapshot_to_a_scan_raw_request_step() {
    let mut raw = FakeGuardrail::new("raw", false);
    raw.flags.insert(FakeFlag::ScanRaw);
    let guardrails: Vec<Arc<dyn PipelineGuardrail>> = vec![Arc::new(raw)];
    let harness = Harness::new(
        guardrails,
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let execution = pipeline_execution(harness.executor());
    let mut data = map(
        r#"{"model":"live","metadata":{"_guardrail_pipelines":[["policy",{"mode":"pre_call","steps":[{"guardrail":"raw"}]}]]}}"#,
    );
    let snapshot = map(r#"{"model":"pristine"}"#);
    let call = Run {
        mode: PipelineMode::PreCall,
        response: None,
        snapshot: Some(&snapshot),
    };
    let outcome = run(&execution, &mut data, &call).await.unwrap();
    assert_eq!(outcome, None);
    assert_eq!(data.get("model"), Some(&value(r#""live""#)));
    let pre_calls = harness.own.pre_calls.lock().unwrap();
    assert_eq!(pre_calls.len(), 1);
    assert_eq!(pre_calls[0].data.get("model"), Some(&text("pristine")));
}

#[tokio::test]
async fn run_writes_back_the_whole_modified_data_without_a_response() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::with_pre(PreScript::ReturnData, PostScript::Nothing),
        FakeUnifiedHooks::default(),
    );
    let execution = pipeline_execution(harness.executor());
    let mut data = map(
        r#"{"model":"gpt","metadata":{"keep":true,"_guardrail_pipelines":[["policy",{"mode":"pre_call","steps":[{"guardrail":"pii","pass_data":true}]}]]}}"#,
    );
    let outcome = run(&execution, &mut data, &pre_call(None)).await.unwrap();
    assert_eq!(outcome, None);
    assert_eq!(
        data.get("hook_data").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(data.get("model"), Some(&value(r#""gpt""#)));
    let metadata = data
        .get("metadata")
        .and_then(JsonValue::as_object)
        .expect("the metadata stays an object");
    assert_eq!(metadata.get("keep"), Some(&JsonValue::Bool(true)));
    assert!(metadata.contains_key("_guardrail_pipelines"));
    assert!(!metadata.contains_key("guardrails"));
}

#[tokio::test]
async fn run_with_a_response_writes_back_only_metadata_buckets() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::with_pre(PreScript::Unchanged, PostScript::AppendRecord),
        FakeUnifiedHooks::default(),
    );
    let execution = pipeline_execution(harness.executor());
    let mut data = map(
        r#"{"model":"gpt","metadata":{"keep":true,"_guardrail_pipelines":[["policy",{"mode":"post_call","steps":[{"guardrail":"pii"}]}]]}}"#,
    );
    let original = value(r#"{"id":"chatcmpl-1"}"#);
    let outcome = run(&execution, &mut data, &post_call(&original))
        .await
        .unwrap();
    assert_eq!(outcome, None);
    assert_eq!(data.get("response"), None);
    assert_eq!(data.get("model"), Some(&value(r#""gpt""#)));
    let metadata = data
        .get("metadata")
        .and_then(JsonValue::as_object)
        .expect("the metadata stays an object");
    assert_eq!(metadata.get(RECORDS_KEY), Some(&value(r#"["from_hook"]"#)));
    assert_eq!(metadata.get("keep"), Some(&JsonValue::Bool(true)));
    let own_posts = harness.own.post_calls.lock().unwrap();
    assert_eq!(
        own_posts[0].response,
        Some(object(vec![("id", text("chatcmpl-1"))]))
    );
}

#[tokio::test]
async fn run_blocks_from_the_second_pipeline_after_the_first_allowed() {
    let harness = Harness::new(
        Vec::new(),
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let execution = pipeline_execution(harness.executor());
    let mut data = map(
        r#"{"model":"gpt","metadata":{"_guardrail_pipelines":[["policy-one",{"mode":"pre_call","steps":[{"guardrail":"other-missing","on_error":"allow"}]}],["policy-two",{"mode":"pre_call","steps":[{"guardrail":"missing-two"}]}]]}}"#,
    );
    let Err(ProxyHookError::Http { status, detail }) =
        run(&execution, &mut data, &pre_call(None)).await
    else {
        panic!("the second pipeline blocks the request");
    };
    assert_eq!(status, 400);
    let body: JsonValue = serde_json::from_str(&detail).expect("the block body is JSON");
    assert_eq!(
        body,
        value(
            r#"{"error":{"message":"Content blocked by guardrail pipeline 'policy-two'","type":"guardrail_pipeline_error","pipeline_context":{"policy":"policy-two","step_results":[{"guardrail":"missing-two","outcome":"error","action":"block"}]}}}"#
        )
    );
}

#[tokio::test]
async fn run_maps_an_executor_error_to_other() {
    let harness = Harness::new(
        vec![guardrail("pii", false)],
        FakeOwnHooks::default(),
        FakeUnifiedHooks::default(),
    );
    let execution = pipeline_execution(harness.executor());
    let mut data = map(
        r#"{"model":"gpt","metadata":"text","litellm_metadata":{"_guardrail_pipelines":[["policy",{"mode":"pre_call","steps":[{"guardrail":"pii"}]}]]}}"#,
    );
    let error = run(&execution, &mut data, &pre_call(None))
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ProxyHookError::Other("metadata must be an object".to_owned())
    );
}
