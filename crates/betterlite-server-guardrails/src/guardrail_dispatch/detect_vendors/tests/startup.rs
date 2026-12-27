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

fn override_bits(flags: u8) -> u16 {
    let result = overrides(flags);
    let actual = [
        result.apply_guardrail,
        result.filter_listed_models,
        result.request.pre_call,
        result.request.moderation,
        result.post_call.success,
        result.post_call.failure,
        result.headers.response_headers,
        result.headers.accepts_call_info,
        result.streaming.chunk,
        result.streaming.iterator,
    ];
    actual
        .into_iter()
        .enumerate()
        .filter(|(_, enabled)| *enabled)
        .fold(0_u16, |mask, (index, _)| mask | (1_u16 << index))
}

#[test]
fn detect_overrides_follows_only_the_set_flags() {
    assert_eq!(override_bits(0_u8), 0_u16);
    assert_eq!(override_bits(PRE), 1_u16 << 2_u32);
    assert_eq!(override_bits(MOD), 1_u16 << 3_u32);
    assert_eq!(override_bits(POST), 1_u16 << 4_u32);
    assert_eq!(override_bits(STREAM), 1_u16 << 9_u32);
}
