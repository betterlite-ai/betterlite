use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::grayswan::error::GRAYSWAN_BLOCK_ERROR_MSG;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::hiddenlayer::evaluation::VIOLATED_POLICY;
use indexmap::IndexMap;
use rstest::rstest;

use super::fixture::Fixture;
use super::{
    ApplyOutcome, GuardrailInputType, LiveGuardrail, apply_text, held_vendor,
    held_vendor_with_environment, text_inputs,
};

#[rstest]
#[case::allowed(r#"{"data":{"guardrailsResult":{"Allowed":true}}}"#, Ok(text_inputs()))]
#[case::blocked(
    r#"{"data":{"guardrailsResult":{"Allowed":false,"Reason":"pii"}}}"#,
    Err(GuardrailFailure::Http { status: 403, detail: "pii".to_owned() })
)]
#[tokio::test]
async fn apply_akto_fixture_verdict_reaches_the_caller(
    #[case] reply: &'static str,
    #[case] expected: ApplyOutcome,
) {
    let fixture = Fixture::serve(reply).await;
    let base = &fixture.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"akto","mode":"pre_call","akto_base_url":"{base}","akto_api_key":"test-key"}}"#
    ))
    .await;
    assert_eq!(apply_text(&live, &mut Object::new()).await, expected);
    let seen = fixture.first();
    assert_eq!(seen.path, "/api/http-proxy");
    assert_eq!(seen.headers["authorization"], "test-key");
}

#[rstest]
#[case::defaults(&[], "1000000", "0")]
#[case::explicit(&[("AKTO_ACCOUNT_ID", "4242"), ("AKTO_VXLAN_ID", "7")], "4242", "7")]
#[tokio::test]
async fn apply_akto_reads_its_connection_and_ids_from_the_environment(
    #[case] extra: &[(&str, &str)],
    #[case] account: &str,
    #[case] vxlan: &str,
) {
    let fixture = Fixture::serve(r#"{"data":{"guardrailsResult":{"Allowed":true}}}"#).await;
    let mut variables = vec![
        ("AKTO_GUARDRAIL_API_BASE", fixture.base.as_str()),
        ("AKTO_API_KEY", "environment-key"),
    ];
    variables.extend_from_slice(extra);
    let live =
        held_vendor_with_environment(r#"{"guardrail":"akto","mode":"pre_call"}"#, &variables).await;
    assert_eq!(
        apply_text(&live, &mut Object::new()).await,
        Ok(text_inputs())
    );
    let seen = fixture.first();
    assert_eq!(seen.path, "/api/http-proxy");
    assert_eq!(seen.headers["authorization"], "environment-key");
    assert_eq!(
        seen.field("akto_account_id"),
        GuardrailValue::Text(account.to_owned())
    );
    assert_eq!(
        seen.field("akto_vxlan_id"),
        GuardrailValue::Text(vxlan.to_owned())
    );
}

#[rstest]
#[case::allowed(r#"{"action":"NONE"}"#, Ok(text_inputs()))]
#[case::blocked(
    r#"{"action":"BLOCKED","blocked_reason":"unsafe"}"#,
    Err(GuardrailFailure::GuardrailRaised {
        guardrail_name: Some("deepkeep".to_owned()),
        message: "unsafe".to_owned(),
        wrap_default_message: false,
        status_code: 400,
        blocked_content: true,
    })
)]
#[tokio::test]
async fn apply_deepkeep_fixture_verdict_reaches_the_caller(
    #[case] reply: &'static str,
    #[case] expected: ApplyOutcome,
) {
    let fixture = Fixture::serve(reply).await;
    let base = &fixture.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"deepkeep","mode":"pre_call","api_base":"{base}","api_key":"test-key","deepkeep_firewall_id":"firewall"}}"#
    ))
    .await;
    assert_eq!(apply_text(&live, &mut Object::new()).await, expected);
    let seen = fixture.first();
    assert_eq!(seen.path, "/v3/openai/beta/litellm_basic_guardrail_api");
    assert_eq!(seen.headers["x-api-key"], "test-key");
    assert_eq!(
        seen.field("additional_provider_specific_params"),
        serde_json::from_str::<GuardrailValue>(r#"{"firewall_id":"firewall"}"#).unwrap()
    );
}

#[tokio::test]
async fn apply_deepkeep_reads_its_connection_from_the_environment() {
    let fixture = Fixture::serve(r#"{"action":"NONE"}"#).await;
    let live = held_vendor_with_environment(
        r#"{"guardrail":"deepkeep","mode":"pre_call"}"#,
        &[
            ("DEEPKEEP_API_BASE", fixture.base.as_str()),
            ("DEEPKEEP_API_KEY", "environment-key"),
            ("DEEPKEEP_FIREWALL_ID", "environment-firewall"),
        ],
    )
    .await;
    assert_eq!(
        apply_text(&live, &mut Object::new()).await,
        Ok(text_inputs())
    );
    let seen = fixture.first();
    assert_eq!(seen.path, "/v3/openai/beta/litellm_basic_guardrail_api");
    assert_eq!(seen.headers["x-api-key"], "environment-key");
    assert_eq!(
        seen.field("additional_provider_specific_params"),
        serde_json::from_str::<GuardrailValue>(r#"{"firewall_id":"environment-firewall"}"#)
            .unwrap()
    );
}

#[rstest]
#[case::allowed(r#"{"violation":0.1}"#, Ok(text_inputs()))]
#[case::blocked(
    r#"{"violation":0.9,"mutation":true,"ipi":false}"#,
    Err(GuardrailFailure::HttpObject {
        status: 400,
        detail: IndexMap::from([
            ("error".to_owned(), GuardrailValue::Text(GRAYSWAN_BLOCK_ERROR_MSG.to_owned())),
            ("violation_location".to_owned(), GuardrailValue::Text("input".to_owned())),
            ("violation".to_owned(), GuardrailValue::Decimal(0.9_f64)),
            ("violated_rules".to_owned(), GuardrailValue::Array(Vec::new())),
            ("mutation".to_owned(), GuardrailValue::Boolean(true)),
            ("ipi".to_owned(), GuardrailValue::Boolean(false)),
        ]),
    })
)]
#[tokio::test]
async fn apply_grayswan_fixture_verdict_reaches_the_caller(
    #[case] reply: &'static str,
    #[case] expected: ApplyOutcome,
) {
    let fixture = Fixture::serve(reply).await;
    let base = &fixture.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"grayswan","mode":"pre_call","api_base":"{base}","api_key":"test-key","on_flagged_action":"block"}}"#
    ))
    .await;
    assert_eq!(apply_text(&live, &mut Object::new()).await, expected);
    let seen = fixture.first();
    assert_eq!(seen.path, "/cygnal/monitor");
    assert_eq!(seen.headers["grayswan-api-key"], "test-key");
}

#[tokio::test]
async fn apply_grayswan_sends_the_dynamic_policy_id() {
    let fixture = Fixture::serve(r#"{"violation":0.1}"#).await;
    let base = &fixture.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"grayswan","mode":"pre_call","api_base":"{base}","api_key":"test-key"}}"#
    ))
    .await;
    let mut data: Object = serde_json::from_str(
        r#"{"guardrails":[{"guard-apply-test":{"extra_body":{"policy_id":"dynamic-policy"}}}]}"#,
    )
    .unwrap();
    assert_eq!(apply_text(&live, &mut data).await, Ok(text_inputs()));
    assert_eq!(
        fixture.first().field("policy_id"),
        GuardrailValue::Text("dynamic-policy".to_owned())
    );
}

#[rstest]
#[case::policy_id(r#"{"policy_id":7}"#, "extra_body.policy_id: invalid type")]
#[case::categories(
    r#"{"categories":{"hate":1}}"#,
    "extra_body.categories.hate: invalid type"
)]
#[case::reasoning_mode(
    r#"{"reasoning_mode":"turbo"}"#,
    "extra_body.reasoning_mode: unknown variant"
)]
#[tokio::test]
async fn apply_grayswan_rejects_a_dynamic_value_of_the_wrong_type_naming_the_field(
    #[case] extra_body: &str,
    #[case] prefix: &str,
) {
    let live = held_vendor(
        r#"{"guardrail":"grayswan","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
    )
    .await;
    let mut data: Object = serde_json::from_str(&format!(
        r#"{{"guardrails":[{{"guard-apply-test":{{"extra_body":{extra_body}}}}}]}}"#
    ))
    .unwrap();
    let Err(GuardrailFailure::Http { status, detail }) = apply_text(&live, &mut data).await else {
        panic!("expected a 400 naming the extra_body field");
    };
    assert_eq!(status, 400);
    assert!(detail.starts_with(prefix), "{detail}");
}

#[rstest]
#[case::object(r#"{"metadata":{"team":"a"}}"#, Some(r#"{"team":"a"}"#))]
#[case::null(r#"{"metadata":null}"#, None)]
#[tokio::test]
async fn apply_grayswan_sends_dynamic_metadata_and_drops_a_null_one(
    #[case] extra_body: &str,
    #[case] sent: Option<&str>,
) {
    let fixture = Fixture::serve(r#"{"violation":0.1}"#).await;
    let base = &fixture.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"grayswan","mode":"pre_call","api_base":"{base}","api_key":"test-key"}}"#
    ))
    .await;
    let mut data: Object = serde_json::from_str(&format!(
        r#"{{"guardrails":[{{"guard-apply-test":{{"extra_body":{extra_body}}}}}]}}"#
    ))
    .unwrap();
    assert_eq!(apply_text(&live, &mut data).await, Ok(text_inputs()));
    let GuardrailValue::Object(fields) = fixture.first().body else {
        panic!("the request body is not a JSON object");
    };
    assert_eq!(
        fields.get("metadata").cloned(),
        sent.map(|metadata| serde_json::from_str::<GuardrailValue>(metadata).unwrap())
    );
}

#[tokio::test]
async fn apply_block_code_execution_verdicts_reach_the_caller() {
    let live = held_vendor(r#"{"guardrail":"block_code_execution","mode":"pre_call"}"#).await;
    assert_eq!(
        apply_text(&live, &mut Object::new()).await,
        Ok(text_inputs())
    );
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("expected a vendor guardrail");
    };
    let mut inputs = text_inputs();
    inputs.texts = Some(vec!["run this ```python\nprint(1)\n```".to_owned()]);
    let Err(GuardrailFailure::ModifyResponse(failure)) = hook
        .apply_guardrail(
            inputs,
            &mut Object::new(),
            GuardrailInputType::Request,
            None,
        )
        .await
    else {
        panic!("expected a request to run a python block to be blocked");
    };
    assert_eq!(
        failure.message,
        "Content blocked: executable code block detected (language: python)"
    );
    assert_eq!(failure.guardrail_name, Some("guard-apply-test".to_owned()));
    assert_eq!(
        failure.detection_info,
        BTreeMap::from([(
            "language".to_owned(),
            GuardrailValue::Text("python".to_owned())
        )])
    );
}

#[tokio::test]
async fn apply_hiddenlayer_fixture_verdicts_reach_the_caller() {
    let allowing = Fixture::serve(r#"{"evaluation":{"action":"Allow"}}"#).await;
    let base = &allowing.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"hiddenlayer","mode":"pre_call","api_base":"{base}","api_key":"test-key","version":1}}"#
    ))
    .await;
    assert_eq!(
        apply_text(&live, &mut Object::new()).await,
        Ok(text_inputs())
    );
    assert_eq!(allowing.first().path, "/detection/v1/interactions");
    let blocking = Fixture::serve(
        r#"{"evaluation":{"action":"Block","threat_level":"high"},"analysis":[{"name":"prompt_injection","detected":true}]}"#,
    )
    .await;
    let blocked_base = &blocking.base;
    let blocked = held_vendor(&format!(
        r#"{{"guardrail":"hiddenlayer","mode":"pre_call","api_base":"{blocked_base}","api_key":"test-key","version":1}}"#
    ))
    .await;
    let Err(GuardrailFailure::HttpObject { status, detail }) =
        apply_text(&blocked, &mut Object::new()).await
    else {
        panic!("expected a structured Hiddenlayer block");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail["error"],
        GuardrailValue::Text(VIOLATED_POLICY.to_owned())
    );
    assert_eq!(
        detail["block_reasons"],
        serde_json::from_str::<GuardrailValue>(r#"["prompt_injection"]"#).unwrap()
    );
    assert_eq!(
        detail["threat_level"],
        GuardrailValue::Text("high".to_owned())
    );
}

#[tokio::test]
async fn apply_crowdstrike_fixture_verdicts_reach_the_caller() {
    let allowing = Fixture::serve(r#"{"result":{"blocked":false,"transformed":false}}"#).await;
    let base = &allowing.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"crowdstrike_aidr","mode":"pre_call","api_base":"{base}","api_key":"test-key"}}"#
    ))
    .await;
    assert_eq!(
        apply_text(&live, &mut Object::new()).await,
        Ok(text_inputs())
    );
    let seen = allowing.first();
    assert_eq!(seen.path, "/v1/guard_chat_completions");
    assert_eq!(seen.headers["authorization"], "Bearer test-key");
    let blocking = Fixture::serve(r#"{"result":{"blocked":true}}"#).await;
    let blocked_base = &blocking.base;
    let blocked = held_vendor(&format!(
        r#"{{"guardrail":"crowdstrike_aidr","mode":"pre_call","api_base":"{blocked_base}","api_key":"test-key"}}"#
    ))
    .await;
    let Err(GuardrailFailure::HttpObject { status, detail }) =
        apply_text(&blocked, &mut Object::new()).await
    else {
        panic!("expected a structured CrowdStrike block");
    };
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        IndexMap::from([
            (
                "error".to_owned(),
                GuardrailValue::Text("Violated CrowdStrike AIDR guardrail policy".to_owned()),
            ),
            (
                "guardrail_name".to_owned(),
                GuardrailValue::Text("guard-apply-test".to_owned()),
            ),
        ])
    );
}

#[tokio::test]
async fn apply_promptguard_fixture_verdicts_reach_the_caller() {
    let allowing = Fixture::serve(r#"{"decision":"allow"}"#).await;
    let base = &allowing.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"promptguard","mode":"pre_call","api_base":"{base}","api_key":"test-key"}}"#
    ))
    .await;
    assert_eq!(
        apply_text(&live, &mut Object::new()).await,
        Ok(text_inputs())
    );
    let seen = allowing.first();
    assert_eq!(seen.path, "/api/v1/guard");
    assert_eq!(seen.headers["x-api-key"], "test-key");
    let blocking = Fixture::serve(
        r#"{"decision":"block","threat_type":"injection","event_id":"e1","confidence":0.9}"#,
    )
    .await;
    let blocked_base = &blocking.base;
    let blocked = held_vendor(&format!(
        r#"{{"guardrail":"promptguard","mode":"pre_call","api_base":"{blocked_base}","api_key":"test-key"}}"#
    ))
    .await;
    let Err(GuardrailFailure::GuardrailRaised {
        guardrail_name,
        message,
        wrap_default_message,
        status_code,
        blocked_content,
    }) = apply_text(&blocked, &mut Object::new()).await
    else {
        panic!("expected a raised PromptGuard block");
    };
    assert_eq!(guardrail_name, Some("guard-apply-test".to_owned()));
    assert_eq!(
        message,
        "Blocked by PromptGuard: injection (confidence=0.9, event_id=e1)"
    );
    assert!(wrap_default_message);
    assert_eq!(status_code, 400);
    assert!(blocked_content);
}

#[rstest]
#[case::allowed(r#"{"action":"NONE","texts":["test input"]}"#, Ok(text_inputs()))]
#[case::blocked(
    r#"{"action":"BLOCKED","blocked_reason":"nope"}"#,
    Err(GuardrailFailure::GuardrailRaised {
        guardrail_name: Some("qostodian_nexus".to_owned()),
        message: "nope".to_owned(),
        wrap_default_message: false,
        status_code: 400,
        blocked_content: true,
    })
)]
#[tokio::test]
async fn apply_qostodian_nexus_fixture_verdict_reaches_the_caller(
    #[case] reply: &'static str,
    #[case] expected: ApplyOutcome,
) {
    let fixture = Fixture::serve(reply).await;
    let base = &fixture.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"qostodian_nexus","mode":"pre_call","api_base":"{base}","additional_provider_specific_params":{{"region":"static","kept":"yes"}}}}"#
    ))
    .await;
    let GuardrailValue::Object(mut data) = serde_json::from_str::<GuardrailValue>(
        r#"{"body":{"guardrails":[{"guard-apply-test":{"extra_body":{"region":"dynamic"}}}]}}"#,
    )
    .unwrap() else {
        panic!("the request data is not an object");
    };
    assert_eq!(apply_text(&live, &mut data).await, expected);
    let seen = fixture.first();
    assert_eq!(seen.path, "/beta/litellm_basic_guardrail_api");
    assert_eq!(
        seen.field("additional_provider_specific_params"),
        serde_json::from_str::<GuardrailValue>(r#"{"region":"dynamic","kept":"yes"}"#).unwrap()
    );
}

#[rstest]
#[case::allowed(
    r#"{"score":90,"status":"passed","evaluationResults":[{"results":[{"flagged":false}]}]}"#,
    Ok(text_inputs())
)]
#[case::blocked(
    r#"{"score":12,"status":"failed","evaluationResults":[{"results":[{"flagged":true}]}]}"#,
    Err(GuardrailFailure::HttpObject {
        status: 400,
        detail: IndexMap::from([
            ("error".to_owned(), GuardrailValue::Text("Violated guardrail policy".to_owned())),
            (
                "qualifire_response".to_owned(),
                serde_json::from_str::<GuardrailValue>(r#"{"score":12,"status":"failed"}"#).unwrap(),
            ),
        ]),
    })
)]
#[tokio::test]
async fn apply_qualifire_fixture_verdict_reaches_the_caller(
    #[case] reply: &'static str,
    #[case] expected: ApplyOutcome,
) {
    let fixture = Fixture::serve(reply).await;
    let base = &fixture.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"qualifire","mode":"pre_call","api_base":"{base}","api_key":"test-key"}}"#
    ))
    .await;
    assert_eq!(apply_text(&live, &mut Object::new()).await, expected);
    let seen = fixture.first();
    assert_eq!(seen.path, "/api/evaluation/evaluate");
    assert_eq!(seen.headers["x-qualifire-api-key"], "test-key");
}

#[rstest]
#[case::allowed(r#"{"should_block":false}"#, Ok(text_inputs()))]
#[case::blocked(
    r#"{"should_block":true,"blocking_due_to":"policy"}"#,
    Err(GuardrailFailure::GuardrailRaised {
        guardrail_name: Some("guard-apply-test".to_owned()),
        message: "Blocked by Singulr, Blocking due to policy".to_owned(),
        wrap_default_message: true,
        status_code: 400,
        blocked_content: true,
    })
)]
#[tokio::test]
async fn apply_singulr_fixture_verdict_reaches_the_caller(
    #[case] reply: &'static str,
    #[case] expected: ApplyOutcome,
) {
    let fixture = Fixture::serve(reply).await;
    let base = &fixture.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"singulr","mode":"pre_call","api_base":"{base}","api_key":"test-key"}}"#
    ))
    .await;
    assert_eq!(apply_text(&live, &mut Object::new()).await, expected);
    assert_eq!(fixture.first().path, "/api/v1/ai-gateway/litellm-v2");
}

#[rstest]
#[case::logging_object_mcp(
    r#"{"litellm_logging_obj":{"call_type":"call_mcp_tool"},"mcp_tool_name":"read_file"}"#,
    "mcp_request"
)]
#[case::logging_object_wins(
    r#"{"litellm_logging_obj":{"call_type":"acompletion"},"call_type":"call_mcp_tool"}"#,
    "request"
)]
#[case::logging_object_without_call_type(
    r#"{"litellm_logging_obj":{},"call_type":"call_mcp_tool"}"#,
    "request"
)]
#[case::request_call_type(r#"{"call_type":"call_mcp_tool"}"#, "mcp_request")]
#[case::chat("{}", "request")]
#[tokio::test]
async fn apply_singulr_logging_object_call_type_picks_the_payload(
    #[case] request_data: &str,
    #[case] scope: &str,
) {
    let fixture = Fixture::serve(r#"{"should_block":false}"#).await;
    let base = &fixture.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"singulr","mode":"pre_call","api_base":"{base}","api_key":"test-key"}}"#
    ))
    .await;
    let mut data: Object = serde_json::from_str(request_data).unwrap();
    apply_text(&live, &mut data).await.unwrap();
    assert_eq!(
        fixture.first().field("guardrail_scope"),
        GuardrailValue::Text(scope.to_owned())
    );
}

#[rstest]
#[case::allowed(r#"{"statusCode":200,"action":"ALLOW"}"#, Ok(text_inputs()))]
#[case::blocked(
    r#"{"statusCode":200,"action":"BLOCK","transactionId":"t1","detectorResponses":{"toxicity":{"action":"BLOCK"}}}"#,
    Err(GuardrailFailure::HttpObject {
        status: 400,
        detail: IndexMap::from([(
            "error".to_owned(),
            GuardrailValue::Text("Content blocked by Zscaler AI Guard: {'transactionId': 't1', 'blockingDetectors': ['toxicity']}".to_owned()),
        )]),
    })
)]
#[tokio::test]
async fn apply_zscaler_fixture_verdict_reaches_the_caller(
    #[case] reply: &'static str,
    #[case] expected: ApplyOutcome,
) {
    let fixture = Fixture::serve(reply).await;
    let base = &fixture.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"zscaler_ai_guard","mode":"pre_call","api_base":"{base}/v1/detection/execute-policy","api_key":"test-key"}}"#
    ))
    .await;
    assert_eq!(apply_text(&live, &mut Object::new()).await, expected);
    let seen = fixture.first();
    assert_eq!(seen.path, "/v1/detection/execute-policy");
    assert_eq!(seen.headers["authorization"], "Bearer test-key");
}
