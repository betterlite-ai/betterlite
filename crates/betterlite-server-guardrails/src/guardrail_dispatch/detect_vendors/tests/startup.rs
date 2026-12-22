use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::detect_vendor_error::DetectVendorError;
use betterlite_guardrails::guardrails_ai_guardrail::error::GuardrailsAiGuardrailError;
use betterlite_guardrails::pangea::error::PangeaGuardrailError;

use super::super::{MOD, POST, PRE, STREAM, overrides};
use crate::guardrails::callback_caps::traits::{
    HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};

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

fn check_no_override_flags() {
    assert_eq!(overrides(0_u8), HookOverrides::default());
}

fn check_pre_call_override() {
    assert_eq!(
        overrides(PRE),
        HookOverrides {
            request: RequestHooks {
                pre_call: true,
                ..RequestHooks::default()
            },
            ..HookOverrides::default()
        }
    );
}

fn check_moderation_override() {
    assert_eq!(
        overrides(MOD),
        HookOverrides {
            request: RequestHooks {
                moderation: true,
                ..RequestHooks::default()
            },
            ..HookOverrides::default()
        }
    );
}

fn check_post_call_override() {
    assert_eq!(
        overrides(POST),
        HookOverrides {
            post_call: PostCallHooks {
                success: true,
                ..PostCallHooks::default()
            },
            ..HookOverrides::default()
        }
    );
}

fn check_streaming_override() {
    assert_eq!(
        overrides(STREAM),
        HookOverrides {
            streaming: StreamingHooks {
                iterator: true,
                ..StreamingHooks::default()
            },
            ..HookOverrides::default()
        }
    );
}

#[test]
fn detect_overrides_follows_only_the_set_flags() {
    check_no_override_flags();
    check_pre_call_override();
    check_moderation_override();
    check_post_call_override();
    check_streaming_override();
}
