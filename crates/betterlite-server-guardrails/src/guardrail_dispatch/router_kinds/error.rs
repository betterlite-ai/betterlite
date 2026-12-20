#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GuardCompletionError {
    // the router's failure as the guardrails read it: the judge logs it and fails open, the content filter shows its message
    #[error("{message}")]
    Failed { status_code: u16, message: String },
    #[error("the proxy router is not set up yet, so the guardrail has no completion to call")]
    EmptySlot,
}
