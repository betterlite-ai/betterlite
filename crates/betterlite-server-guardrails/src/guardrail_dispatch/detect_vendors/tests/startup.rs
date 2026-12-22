use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::detect_vendor_error::DetectVendorError;
use betterlite_guardrails::guardrails_ai_guardrail::error::GuardrailsAiGuardrailError;
use betterlite_guardrails::pangea::error::PangeaGuardrailError;

use super::super::{MOD, POST, PRE, STREAM, overrides};

#[test]
fn detect_guardrails_ai_missing_guard_name_does_not_skip_startup() {
    let error = DetectVendorError::GuardrailsAi(GuardrailsAiGuardrailError::MissingGuardName);
    assert!(!error.skips_startup());
    let build = ClassBuildError::DetectVendor(error);
    assert!(!build.skips_startup());
}

#[test]
fn detect_pangea_missing_guardrail_name_skips_startup() {
    let error = DetectVendorError::Pangea(PangeaGuardrailError::MissingGuardrailName);
    assert!(error.skips_startup());
}

#[test]
fn detect_overrides_follows_only_the_set_flags() {
    let none = overrides(0_u8);
    assert!(!none.request.pre_call);
    assert!(!none.request.moderation);
    assert!(!none.post_call.success);
    assert!(!none.streaming.iterator);
    let pre = overrides(PRE);
    assert!(pre.request.pre_call);
    assert!(!pre.request.moderation);
    assert!(!pre.post_call.success);
    assert!(!pre.streaming.iterator);
    let moderation = overrides(MOD);
    assert!(!moderation.request.pre_call);
    assert!(moderation.request.moderation);
    assert!(!moderation.post_call.success);
    assert!(!moderation.streaming.iterator);
    let post = overrides(POST);
    assert!(!post.request.pre_call);
    assert!(!post.request.moderation);
    assert!(post.post_call.success);
    assert!(!post.streaming.iterator);
    let stream = overrides(STREAM);
    assert!(!stream.request.pre_call);
    assert!(!stream.request.moderation);
    assert!(!stream.post_call.success);
    assert!(stream.streaming.iterator);
}
