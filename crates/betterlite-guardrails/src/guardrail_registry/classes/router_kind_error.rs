use thiserror::Error;

use crate::content_filter_guard::error::ContentFilterBuildError;
use crate::judge::error::JudgeError;
use crate::pattern_matching::PatternError;

// the errors of the two held guardrails that call the proxy's router
#[derive(Debug, Error)]
pub enum RouterKindError {
    #[error("guardrail {guardrail} needs the proxy router, and its completion slot is still empty")]
    EmptySlot { guardrail: String },
    #[error(transparent)]
    ContentFilter(#[from] ContentFilterBuildError),
    #[error(transparent)]
    Judge(#[from] JudgeError),
    #[error("litellm_params.mode of guardrail {guardrail} is not a judge event hook")]
    JudgeMode {
        guardrail: String,
        #[source]
        source: serde_json::Error,
    },
}

impl RouterKindError {
    // LiteLLM skips a guardrail only on ValueError or TypeError; re.error and the blocked words file errors stop startup.
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        match self {
            Self::EmptySlot { .. }
            | Self::Judge(JudgeError::Blocked { .. })
            | Self::ContentFilter(
                ContentFilterBuildError::BlockedWords(_)
                | ContentFilterBuildError::Pattern(
                    PatternError::Regex(_) | PatternError::TooLarge | PatternError::InvalidSpan,
                ),
            ) => false,
            Self::JudgeMode { .. }
            | Self::Judge(_)
            | Self::ContentFilter(
                ContentFilterBuildError::Base(_) | ContentFilterBuildError::Pattern(_),
            ) => true,
        }
    }
}
