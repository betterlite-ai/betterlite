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
    [
        (0_u8, 0_u16),
        (PRE, 1_u16 << 2_u32),
        (MOD, 1_u16 << 3_u32),
        (POST, 1_u16 << 4_u32),
        (STREAM, 1_u16 << 9_u32),
    ]
    .into_iter()
    .for_each(|(flags, expected)| {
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
        let enabled = actual
            .into_iter()
            .enumerate()
            .filter(|(_, flag)| *flag)
            .fold(0_u16, |mask, (index, _)| mask | (1_u16 << index));
        assert_eq!(enabled, expected, "flags {flags}");
    });
}
