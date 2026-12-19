use betterlite_core::routes::{CallType, hook_call_type::HookCallType};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimiterChoice {
    Main,
    Batch,
}

// LiteLLM's get_rate_limiter_for_call_type: only acreate_batch hands the call to the batch limiter
#[must_use]
pub const fn select_call_type_limiter(call_type: HookCallType) -> LimiterChoice {
    match call_type {
        HookCallType::Known(CallType::AcreateBatch) => LimiterChoice::Batch,
        HookCallType::Known(_) => LimiterChoice::Main,
        HookCallType::Unlisted(name) => {
            if matches!(name.as_bytes(), b"acreate_batch") {
                LimiterChoice::Batch
            } else {
                LimiterChoice::Main
            }
        }
    }
}
