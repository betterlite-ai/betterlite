use super::{
    LakeraServer, applied_guardrails, assert_vendor, choice_content, first_message_content,
    fixture_server, live, prompt_request,
};
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::tests::caller;
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use std::sync::Arc;

const V2_JAILBREAK: &str = r#"{"flagged":true,"breakdown":[{"detected":true,"detector_type":"prompt_attack/jailbreak"}],"payload":[]}"#;

async fn lakera_guardrail(
    kind: &str,
    id: &str,
    mode: &str,
    response: &'static str,
) -> (Arc<LiveGuardrail>, LakeraServer) {
    let server = fixture_server(response).await;
    let params = format!(
        r#"{{"guardrail":"{kind}","mode":{mode},"default_on":true,"api_base":"{base}","api_key":"test-key"}}"#,
        base = server.base
    );
    (live(id, &params).await, server)
}

#[tokio::test]
async fn builtin_lakera_builds_with_its_two_hooks() {
    let guardrail = live("lakera", r#"{"guardrail":"lakera","mode":"pre_call"}"#).await;
    let expected = HookOverrides {
        apply_guardrail: false,
        filter_listed_models: false,
        request: RequestHooks {
            pre_call: true,
            moderation: true,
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
            iterator: false,
        },
    };
    assert_vendor(&guardrail, "lakeraAI_Moderation", expected);
}

#[tokio::test]
async fn builtin_lakera_v2_builds_with_its_three_hooks() {
    let guardrail = live(
        "lakera-v2",
        r#"{"guardrail":"lakera_v2","mode":"pre_call","api_key":"test-key"}"#,
    )
    .await;
    let expected = HookOverrides {
        request: RequestHooks {
            pre_call: true,
            moderation: true,
        },
        post_call: PostCallHooks {
            success: true,
            failure: false,
        },
        apply_guardrail: false,
        filter_listed_models: false,
        headers: HeaderHooks {
            response_headers: false,
            accepts_call_info: false,
        },
        streaming: StreamingHooks {
            chunk: false,
            iterator: false,
        },
    };
    assert_vendor(&guardrail, "LakeraAIGuardrail", expected);
}

#[tokio::test]
async fn builtin_lakera_blocks_only_the_moderation_hook_selected_by_its_default() {
    let (guardrail, _server) = lakera_guardrail(
        "lakera",
        "lakera-http",
        r#""during_call""#,
        r#"{"results":[{"flagged":true}]}"#,
    )
    .await;
    let mut data = prompt_request("malicious prompt");
    assert!(matches!(
        guardrail.pre_call(&caller(), &mut data, "completion").await,
        Ok(PreCallOutcome::Unchanged)
    ));
    let failure = guardrail
        .moderation(None, &mut data, "completion")
        .await
        .expect_err("the selected moderation hook rejects a flagged prompt");
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
}

#[tokio::test]
async fn builtin_lakera_v2_blocks_a_flagged_prompt_in_pre_call() {
    let (guardrail, _server) =
        lakera_guardrail("lakera_v2", "lakera-v2-http", r#""pre_call""#, V2_JAILBREAK).await;
    let mut data = prompt_request("malicious prompt");
    let failure = guardrail
        .pre_call(&caller(), &mut data, "completion")
        .await
        .expect_err("the v2 pre-call hook rejects a flagged prompt");
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
}

#[tokio::test]
async fn builtin_lakera_v2_blocks_a_flagged_prompt_in_moderation() {
    let (guardrail, _server) = lakera_guardrail(
        "lakera_v2",
        "lakera-v2-moderation",
        r#""during_call""#,
        V2_JAILBREAK,
    )
    .await;
    let mut data = prompt_request("malicious prompt");
    let failure = guardrail
        .moderation(None, &mut data, "completion")
        .await
        .expect_err("the v2 moderation hook rejects a flagged prompt");
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
}

#[tokio::test]
async fn builtin_lakera_v2_passes_a_clean_prompt() {
    let (guardrail, _server) = lakera_guardrail(
        "lakera_v2",
        "lakera-v2-clean",
        r#""pre_call""#,
        r#"{"flagged":false,"breakdown":[],"payload":[]}"#,
    )
    .await;
    let mut data = prompt_request("malicious prompt");
    guardrail
        .pre_call(&caller(), &mut data, "completion")
        .await
        .expect("a clean Lakera v2 answer passes");
}

#[tokio::test]
async fn builtin_lakera_v2_masks_pii_from_a_flagged_prompt() {
    let (guardrail, _server) = lakera_guardrail(
        "lakera_v2",
        "lakera-v2-mask",
        r#""pre_call""#,
        r#"{"flagged":true,"breakdown":[{"detected":true,"detector_type":"pii/email"}],"payload":[{"message_id":0,"start":6,"end":19,"detector_type":"pii/email"}]}"#,
    )
    .await;
    let mut data = prompt_request("email a@example.com");
    guardrail
        .pre_call(&caller(), &mut data, "completion")
        .await
        .expect("PII-only responses are masked");
    assert_eq!(
        first_message_content(&data),
        Some(&GuardrailValue::Text("email [MASKED EMAIL]".to_owned()))
    );
    assert_eq!(
        applied_guardrails(&data),
        Some(&GuardrailValue::Array(vec![GuardrailValue::Text(
            "guard-lakera-v2-mask".to_owned(),
        )]))
    );
}

#[tokio::test]
async fn builtin_lakera_v2_masks_pii_from_a_successful_response() {
    let (guardrail, _server) = lakera_guardrail(
        "lakera_v2",
        "lakera-v2-post-call-mask",
        r#""post_call""#,
        r#"{"flagged":true,"breakdown":[{"detected":true,"detector_type":"pii/email"}],"payload":[{"message_id":1,"start":6,"end":19,"detector_type":"pii/email"}]}"#,
    )
    .await;
    let mut data = prompt_request("malicious prompt");
    let mut response: GuardrailValue = serde_json::from_str(
        r#"{"choices":[{"message":{"role":"assistant","content":"email a@example.com"}}]}"#,
    )
    .unwrap();
    let updated = guardrail
        .post_call_success(None, &mut data, Some(&mut response))
        .await
        .expect("the v2 post-call hook masks PII");
    assert_eq!(updated.as_ref(), Some(&response));
    assert_eq!(
        choice_content(&response),
        Some(&GuardrailValue::Text("email [MASKED EMAIL]".to_owned()))
    );
}
