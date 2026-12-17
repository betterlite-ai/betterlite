use super::APPLY_ONLY;

#[test]
fn apply_only_overrides_enable_only_apply_guardrail() {
    assert!(APPLY_ONLY.apply_guardrail);
    assert!(!APPLY_ONLY.filter_listed_models);
    assert!(!APPLY_ONLY.request.pre_call);
    assert!(!APPLY_ONLY.request.moderation);
    assert!(!APPLY_ONLY.post_call.success);
    assert!(!APPLY_ONLY.post_call.failure);
    assert!(!APPLY_ONLY.headers.response_headers);
    assert!(!APPLY_ONLY.headers.accepts_call_info);
    assert!(!APPLY_ONLY.streaming.chunk);
    assert!(!APPLY_ONLY.streaming.iterator);
}
