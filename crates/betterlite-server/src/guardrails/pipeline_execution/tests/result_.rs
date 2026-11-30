use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::io;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::guardrails::streaming_rewrite::failure::UndeliverableStreamRewrite;
use betterlite_guardrails::guardrail_base::failure::{
    GuardrailFailure, ModifyResponseFailure, SensitiveDataRouteFailure,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::pipeline::{PipelineAction, PipelineExecutionResult, StepOutcome};
use indexmap::IndexMap;
use rstest::rstest;

use super::support::{
    callback, hook_execution, map, result as execution_result, step_result, value, with_message,
    with_modified, with_original,
};
use crate::guardrails::callback_caps::errors::{
    ModifiedResponseError, ProxyHookError, SensitiveRouteError,
};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::hook_execution::execute::HookExecution;
use crate::guardrails::pipeline_execution::result::{
    PipelineResultContext, handle_pipeline_result, mapped_failure,
};
use crate::guardrails::pipeline_executor::tests::support::text;

fn handle(
    context: PipelineResultContext<'_>,
    result: PipelineExecutionResult,
    data: &mut JsonMap,
    policy_name: &str,
    original_response: Option<&JsonValue>,
) -> Result<(), ProxyHookError> {
    handle_pipeline_result(context, result, data, policy_name, original_response)
}

#[test]
fn result_allow_merges_the_whole_modified_data_without_a_response() {
    let hooks = hook_execution();
    let mut data = map(r#"{"model":"gpt","metadata":{"keep":true}}"#);
    let executed = with_modified(
        execution_result(
            PipelineAction::Allow,
            vec![step_result("pii", StepOutcome::Pass, PipelineAction::Allow)],
        ),
        r#"{"model":"gpt-4o","edited":true,"metadata":{"keep":true,"applied_guardrails":["pii"]}}"#,
    );
    handle(
        PipelineResultContext {
            hooks: &hooks,
            callbacks: &[],
        },
        executed,
        &mut data,
        "policy",
        None,
    )
    .unwrap();
    assert_eq!(
        data,
        map(
            r#"{"model":"gpt-4o","edited":true,"metadata":{"keep":true,"applied_guardrails":["pii"]}}"#
        )
    );
}

#[test]
fn result_allow_with_an_original_response_merges_only_the_metadata_buckets() {
    let hooks = hook_execution();
    let mut data = map(r#"{"model":"gpt","metadata":{"keep":true}}"#);
    let original = value(r#"{"id":"chatcmpl-1"}"#);
    let executed = with_modified(
        execution_result(
            PipelineAction::Allow,
            vec![step_result("pii", StepOutcome::Pass, PipelineAction::Allow)],
        ),
        r#"{"model":"changed","response":{"id":"new"},"metadata":{"applied_guardrails":["pii"],"guardrails":["pii"]},"litellm_metadata":{"cost":1}}"#,
    );
    handle(
        PipelineResultContext {
            hooks: &hooks,
            callbacks: &[],
        },
        executed,
        &mut data,
        "policy",
        Some(&original),
    )
    .unwrap();
    assert_eq!(
        data,
        map(
            r#"{"model":"gpt","metadata":{"keep":true,"applied_guardrails":["pii"]},"litellm_metadata":{"cost":1}}"#
        )
    );
}

#[test]
fn result_block_without_a_callback_fails_with_the_pipeline_body() {
    let hooks = hook_execution();
    let mut data = map(r#"{"model":"gpt"}"#);
    let executed = execution_result(
        PipelineAction::Block,
        vec![step_result("pii", StepOutcome::Fail, PipelineAction::Block)],
    );
    let Err(ProxyHookError::Http { status, detail }) = handle(
        PipelineResultContext {
            hooks: &hooks,
            callbacks: &[],
        },
        executed,
        &mut data,
        "policy",
        None,
    ) else {
        panic!("a block without an original exception is an HTTP 400");
    };
    assert_eq!(status, 400);
    let body: JsonValue = serde_json::from_str(&detail).expect("the block body is JSON");
    assert_eq!(
        body,
        value(
            r#"{"error":{"message":"Content blocked by guardrail pipeline 'policy'","type":"guardrail_pipeline_error","pipeline_context":{"policy":"policy","step_results":[{"guardrail":"pii","outcome":"fail","action":"block"}]}}}"#
        )
    );
    assert_eq!(data, map(r#"{"model":"gpt"}"#));
}

#[test]
fn result_block_records_the_blocking_guardrail_and_enriches_the_http_error() {
    let hooks = hook_execution();
    let callbacks: Vec<Arc<dyn ProxyCallback>> = vec![callback("pii")];
    let mut data = map(r#"{"model":"gpt"}"#);
    let executed = with_original(
        with_modified(
            execution_result(
                PipelineAction::Block,
                vec![step_result("pii", StepOutcome::Fail, PipelineAction::Block)],
            ),
            r#"{"metadata":{"applied_guardrails":["from_step"]}}"#,
        ),
        GuardrailFailure::Http {
            status: 403,
            detail: r#"{"message":"denied"}"#.to_owned(),
        },
    );
    let Err(ProxyHookError::Http { status, detail }) = handle(
        PipelineResultContext {
            hooks: &hooks,
            callbacks: &callbacks,
        },
        executed,
        &mut data,
        "policy",
        None,
    ) else {
        panic!("an intervention re-raises the original HTTP error");
    };
    assert_eq!(status, 403);
    let enriched: JsonValue = serde_json::from_str(&detail).expect("the enriched detail is JSON");
    assert_eq!(
        enriched,
        value(r#"{"guardrail_mode":"pre_call","guardrail_name":"pii","message":"denied"}"#)
    );
    let metadata = data
        .get("metadata")
        .and_then(JsonValue::as_object)
        .expect("the applied guardrails are recorded in metadata");
    assert_eq!(
        metadata.get("applied_guardrails"),
        Some(&value(r#"["from_step","pii"]"#))
    );
}

enum FlowFailure {
    SensitiveRoute,
    ModifyResponse,
}

fn flow_failure(kind: FlowFailure) -> GuardrailFailure {
    match kind {
        FlowFailure::SensitiveRoute => {
            GuardrailFailure::SensitiveDataRoute(Box::new(SensitiveDataRouteFailure {
                route_to_model: "secure".to_owned(),
                session_id: "session".to_owned(),
                guardrail_name: Some("pii".to_owned()),
                detection_info: BTreeMap::new(),
                message: None,
                sticky_session_routing: true,
            }))
        }
        FlowFailure::ModifyResponse => {
            GuardrailFailure::ModifyResponse(Box::new(ModifyResponseFailure {
                message: "rewritten".to_owned(),
                model: "gpt".to_owned(),
                request_data: BTreeMap::new(),
                guardrail_name: Some("pii".to_owned()),
                detection_info: BTreeMap::new(),
                original_response: None,
            }))
        }
    }
}

#[rstest]
#[case::sensitive_route(flow_failure(FlowFailure::SensitiveRoute))]
#[case::modify_response(flow_failure(FlowFailure::ModifyResponse))]
fn result_block_with_a_flow_changing_original_fails_with_the_pipeline_body(
    #[case] original: GuardrailFailure,
) {
    let hooks = hook_execution();
    let callbacks: Vec<Arc<dyn ProxyCallback>> = vec![callback("pii")];
    let mut data = map(r#"{"model":"gpt"}"#);
    let executed = with_original(
        with_modified(
            execution_result(
                PipelineAction::Block,
                vec![step_result("pii", StepOutcome::Fail, PipelineAction::Block)],
            ),
            r#"{"metadata":{"applied_guardrails":["from_step"]}}"#,
        ),
        original,
    );
    let Err(ProxyHookError::Http { status, detail }) = handle(
        PipelineResultContext {
            hooks: &hooks,
            callbacks: &callbacks,
        },
        executed,
        &mut data,
        "policy",
        None,
    ) else {
        panic!("a flow-changing original gives the generic pipeline 400");
    };
    assert_eq!(status, 400);
    let body: JsonValue = serde_json::from_str(&detail).expect("the block body is JSON");
    assert_eq!(
        body,
        value(
            r#"{"error":{"message":"Content blocked by guardrail pipeline 'policy'","type":"guardrail_pipeline_error","pipeline_context":{"policy":"policy","step_results":[{"guardrail":"pii","outcome":"fail","action":"block"}]}}}"#
        )
    );
    let metadata = data
        .get("metadata")
        .and_then(JsonValue::as_object)
        .expect("the raising guardrail is recorded");
    assert_eq!(
        metadata.get("applied_guardrails"),
        Some(&value(r#"["from_step","pii"]"#))
    );
}

#[test]
fn result_modify_response_fails_with_the_message_and_original_response() {
    let hooks = hook_execution();
    let mut data = map(r#"{"model":"gpt-4o"}"#);
    let original = value(r#"{"id":"chatcmpl-1"}"#);
    let executed = with_message(
        execution_result(
            PipelineAction::ModifyResponse,
            vec![step_result(
                "pii",
                StepOutcome::Pass,
                PipelineAction::ModifyResponse,
            )],
        ),
        "blocked by policy",
    );
    let error = handle(
        PipelineResultContext {
            hooks: &hooks,
            callbacks: &[],
        },
        executed,
        &mut data,
        "policy",
        Some(&original),
    )
    .unwrap_err();
    assert_eq!(
        error,
        ProxyHookError::ModifyResponse(Box::new(ModifiedResponseError {
            message: "blocked by policy".to_owned(),
            model: "gpt-4o".to_owned(),
            guardrail_name: Some("pipeline:policy".to_owned()),
            detection_info: BTreeMap::new(),
            original_response: Some(original),
        }))
    );
}

#[test]
fn result_modify_response_uses_defaults_for_an_empty_message_and_missing_model() {
    let hooks = hook_execution();
    let mut data = map(r#"{"metadata":{"keep":true}}"#);
    let executed = with_message(
        with_modified(
            execution_result(
                PipelineAction::ModifyResponse,
                vec![step_result(
                    "pii",
                    StepOutcome::Pass,
                    PipelineAction::ModifyResponse,
                )],
            ),
            r#"{"metadata":{"applied_guardrails":["from_step"]}}"#,
        ),
        "",
    );
    let error = handle(
        PipelineResultContext {
            hooks: &hooks,
            callbacks: &[],
        },
        executed,
        &mut data,
        "policy",
        None,
    )
    .unwrap_err();
    assert_eq!(
        error,
        ProxyHookError::ModifyResponse(Box::new(ModifiedResponseError {
            message: "Response modified by pipeline".to_owned(),
            model: "unknown".to_owned(),
            guardrail_name: Some("pipeline:policy".to_owned()),
            detection_info: BTreeMap::new(),
            original_response: None,
        }))
    );
    let metadata = data
        .get("metadata")
        .and_then(JsonValue::as_object)
        .expect("the metadata writes merge before the failure");
    assert_eq!(
        metadata.get("applied_guardrails"),
        Some(&value(r#"["from_step"]"#))
    );
}

#[test]
fn result_next_merges_the_metadata_buckets_and_succeeds() {
    let hooks = hook_execution();
    let mut data = map(r#"{"model":"gpt","metadata":{"keep":true}}"#);
    let executed = with_modified(
        execution_result(
            PipelineAction::Next,
            vec![step_result("pii", StepOutcome::Pass, PipelineAction::Next)],
        ),
        r#"{"metadata":{"applied_guardrails":["from_step"],"guardrails":["pii"]},"litellm_metadata":{"cost":1}}"#,
    );
    handle(
        PipelineResultContext {
            hooks: &hooks,
            callbacks: &[],
        },
        executed,
        &mut data,
        "policy",
        None,
    )
    .unwrap();
    assert_eq!(
        data,
        map(
            r#"{"model":"gpt","metadata":{"keep":true,"applied_guardrails":["from_step"]},"litellm_metadata":{"cost":1}}"#
        )
    );
}

#[test]
fn result_rejects_modified_data_that_is_not_an_object() {
    let hooks = hook_execution();
    let mut data = map(r#"{"model":"gpt"}"#);
    let executed = with_modified(
        execution_result(PipelineAction::Allow, Vec::new()),
        r#"["not","an","object"]"#,
    );
    let error = handle(
        PipelineResultContext {
            hooks: &hooks,
            callbacks: &[],
        },
        executed,
        &mut data,
        "policy",
        None,
    )
    .unwrap_err();
    assert_eq!(
        error,
        ProxyHookError::Other(
            "the pipeline result's modified_data is not a JSON object".to_owned()
        )
    );
    assert_eq!(data, map(r#"{"model":"gpt"}"#));
}

#[test]
fn result_maps_every_guardrail_failure() {
    let cases: Vec<(GuardrailFailure, ProxyHookError)> = vec![
        (
            GuardrailFailure::Http {
                status: 418,
                detail: "teapot".to_owned(),
            },
            ProxyHookError::Http {
                status: 418,
                detail: "teapot".to_owned(),
            },
        ),
        (
            GuardrailFailure::HttpObject {
                status: 400,
                detail: IndexMap::from([("error".to_owned(), text("blocked"))]),
            },
            ProxyHookError::Http {
                status: 400,
                detail: r#"{"error":"blocked"}"#.to_owned(),
            },
        ),
        (
            GuardrailFailure::GuardrailRaised {
                guardrail_name: Some("pii".to_owned()),
                message: "no".to_owned(),
                wrap_default_message: true,
                status_code: 403,
                blocked_content: true,
            },
            ProxyHookError::GuardrailRaised {
                message: "Guardrail raised an exception, Guardrail: pii, Message: no".to_owned(),
                guardrail_name: Some("pii".to_owned()),
                status: 403,
                blocked_content: true,
            },
        ),
        (
            GuardrailFailure::BlockedPii {
                entity_type: "EMAIL".to_owned(),
                guardrail_name: Some("pii".to_owned()),
                status_code: 422,
            },
            ProxyHookError::GuardrailRaised {
                message: "Blocked entity detected: EMAIL by Guardrail: pii. This entity is not allowed to be used in this request."
                    .to_owned(),
                guardrail_name: Some("pii".to_owned()),
                status: 422,
                blocked_content: false,
            },
        ),
        (
            GuardrailFailure::ModifyResponse(Box::new(ModifyResponseFailure {
                message: "rewritten".to_owned(),
                model: "gpt".to_owned(),
                request_data: BTreeMap::new(),
                guardrail_name: Some("pii".to_owned()),
                detection_info: BTreeMap::from([("entity".to_owned(), text("EMAIL"))]),
                original_response: Some(text("old")),
            })),
            ProxyHookError::ModifyResponse(Box::new(ModifiedResponseError {
                message: "rewritten".to_owned(),
                model: "gpt".to_owned(),
                guardrail_name: Some("pii".to_owned()),
                detection_info: BTreeMap::from([(
                    "entity".to_owned(),
                    value(r#""EMAIL""#),
                )]),
                original_response: Some(value(r#""old""#)),
            })),
        ),
        (
            GuardrailFailure::SensitiveDataRoute(Box::new(SensitiveDataRouteFailure {
                route_to_model: "secure".to_owned(),
                session_id: "session".to_owned(),
                guardrail_name: Some("pii".to_owned()),
                detection_info: BTreeMap::new(),
                message: None,
                sticky_session_routing: true,
            })),
            ProxyHookError::SensitiveDataRoute(Box::new(SensitiveRouteError {
                session_id: "session".to_owned(),
                route_to_model: "secure".to_owned(),
                guardrail_name: Some("pii".to_owned()),
                sticky_session_routing: true,
                detection_info: BTreeMap::new(),
            })),
        ),
        (
            GuardrailFailure::Undeliverable(UndeliverableStreamRewrite {
                guardrail_name: "pii".to_owned(),
                reason: "no target".to_owned(),
            }),
            ProxyHookError::Other(
                "Guardrail 'pii' rewrote the streamed response but the rewrite cannot be written back to the stream: no target"
                    .to_owned(),
            ),
        ),
        (
            GuardrailFailure::Other("boom".to_owned()),
            ProxyHookError::Other("boom".to_owned()),
        ),
    ];
    for (failure, expected) in cases {
        let boxed: Box<dyn StdError + Send + Sync> = Box::new(failure);
        assert_eq!(mapped_failure(boxed.as_ref()), expected);
    }
    let plain: Box<dyn StdError + Send + Sync> = Box::new(io::Error::other("disk"));
    assert_eq!(
        mapped_failure(plain.as_ref()),
        ProxyHookError::Other("disk".to_owned())
    );
}

#[test]
fn result_block_uses_the_last_step_result_for_the_callback() {
    let hooks = hook_execution();
    let callbacks: Vec<Arc<dyn ProxyCallback>> = vec![callback("first"), callback("last")];
    let mut data = map(r#"{"model":"gpt"}"#);
    let executed = with_original(
        with_modified(
            execution_result(
                PipelineAction::Block,
                vec![
                    step_result("first", StepOutcome::Pass, PipelineAction::Allow),
                    step_result("last", StepOutcome::Fail, PipelineAction::Block),
                ],
            ),
            r#"{"metadata":{"applied_guardrails":["from_step"]}}"#,
        ),
        GuardrailFailure::Http {
            status: 403,
            detail: r#"{"message":"denied"}"#.to_owned(),
        },
    );
    let Err(ProxyHookError::Http { status, detail }) = handle(
        PipelineResultContext {
            hooks: &hooks,
            callbacks: &callbacks,
        },
        executed,
        &mut data,
        "policy",
        None,
    ) else {
        panic!("an intervention re-raises the original HTTP error");
    };
    assert_eq!(status, 403);
    let enriched: JsonValue = serde_json::from_str(&detail).expect("the enriched detail is JSON");
    assert_eq!(
        enriched,
        value(r#"{"guardrail_mode":"pre_call","guardrail_name":"last","message":"denied"}"#)
    );
    let metadata = data
        .get("metadata")
        .and_then(JsonValue::as_object)
        .expect("the blocking guardrail is recorded in metadata");
    assert_eq!(
        metadata.get("applied_guardrails"),
        Some(&value(r#"["from_step","last"]"#))
    );
}

#[test]
fn result_block_with_no_step_results_fails_with_an_empty_step_list() {
    let hooks = hook_execution();
    let callbacks: Vec<Arc<dyn ProxyCallback>> = vec![callback("pii")];
    let mut data = map(r#"{"model":"gpt"}"#);
    let executed = with_modified(
        execution_result(PipelineAction::Block, Vec::new()),
        r#"{"metadata":{"applied_guardrails":["from_step"]}}"#,
    );
    let Err(ProxyHookError::Http { status, detail }) = handle(
        PipelineResultContext {
            hooks: &hooks,
            callbacks: &callbacks,
        },
        executed,
        &mut data,
        "policy",
        None,
    ) else {
        panic!("a block without step results is an HTTP 400");
    };
    assert_eq!(status, 400);
    let body: JsonValue = serde_json::from_str(&detail).expect("the block body is JSON");
    assert_eq!(
        body,
        value(
            r#"{"error":{"message":"Content blocked by guardrail pipeline 'policy'","type":"guardrail_pipeline_error","pipeline_context":{"policy":"policy","step_results":[]}}}"#
        )
    );
    let metadata = data
        .get("metadata")
        .and_then(JsonValue::as_object)
        .expect("the metadata writes merge before the failure");
    assert_eq!(
        metadata.get("applied_guardrails"),
        Some(&value(r#"["from_step"]"#))
    );
}
