// The router's failure as the guardrails read it: the judge logs it and fails open, the content filter shows its message
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GuardCompletionError {
    #[error("{message}")]
    Failed { status_code: u16, message: String },
}
