use super::super::tests::{install, ports, runtime};
use super::super::vendor_hook::VendorHook as _;
use super::super::{classes::GuardrailClasses, live::LiveGuardrail};
use std::sync::Arc;

async fn live(id: &str, params: &str) -> Arc<LiveGuardrail> {
    let (held, store) = runtime(ports());
    install(&held, id, params).await;
    GuardrailClasses::new(held, store).live(id).await.unwrap()
}

fn assert_vendor(
    live: &LiveGuardrail,
    class_name: &str,
    pre: bool,
    moderation: bool,
    post: bool,
    stream: bool,
    apply: bool,
) {
    let LiveGuardrail::Vendor(hook) = live else {
        panic!("the built-in guardrail must be a vendor hook");
    };
    assert_eq!(hook.class_name(), class_name);
    let overrides = live.overrides();
    assert_eq!(overrides.request.pre_call, pre);
    assert_eq!(overrides.request.moderation, moderation);
    assert_eq!(overrides.post_call.success, post);
    assert_eq!(overrides.streaming.iterator, stream);
    assert_eq!(overrides.apply_guardrail, apply);
}

#[tokio::test]
async fn builtin_bedrock_builds_with_its_five_hooks() {
    let guardrail = live(
        "bedrock",
        r#"{"guardrail":"bedrock","mode":"pre_call","guardrailIdentifier":"identifier","guardrailVersion":"1"}"#,
    )
    .await;
    assert_vendor(&guardrail, "BedrockGuardrail", true, true, true, true, true);
}

#[tokio::test]
async fn builtin_lakera_builds_with_its_two_hooks() {
    let guardrail = live("lakera", r#"{"guardrail":"lakera","mode":"pre_call"}"#).await;
    assert_vendor(
        &guardrail,
        "lakeraAI_Moderation",
        true,
        true,
        false,
        false,
        false,
    );
}

#[tokio::test]
async fn builtin_lakera_v2_builds_with_its_three_hooks() {
    let guardrail = live(
        "lakera-v2",
        r#"{"guardrail":"lakera_v2","mode":"pre_call","api_key":"test-key"}"#,
    )
    .await;
    assert_vendor(
        &guardrail,
        "LakeraAIGuardrail",
        true,
        true,
        true,
        false,
        false,
    );
}
