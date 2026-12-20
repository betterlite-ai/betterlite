use thiserror::Error;

use crate::content_filter_guard::error::ContentFilterBuildError;
use crate::judge::error::JudgeError;
use crate::pattern_matching::PatternError;

// the errors of the two held guardrails that call the proxy's router, boxed so ClassBuildError stays small
#[derive(Debug, Error)]
pub enum RouterKindError {
    #[error(transparent)]
    ContentFilterStops(Box<ContentFilterBuildError>),
    #[error(transparent)]
    ContentFilterSkips(Box<ContentFilterBuildError>),
    #[error(transparent)]
    Judge(Box<JudgeError>),
    #[error("litellm_params.mode of guardrail {guardrail} is not a judge event hook")]
    JudgeMode {
        guardrail: String,
        #[source]
        source: serde_json::Error,
    },
}

impl From<ContentFilterBuildError> for RouterKindError {
    // LiteLLM skips a guardrail only on ValueError or TypeError; re.error and the blocked words file errors stop startup.
    fn from(error: ContentFilterBuildError) -> Self {
        match error {
            ContentFilterBuildError::BlockedWords(_)
            | ContentFilterBuildError::Pattern(
                PatternError::Regex(_) | PatternError::TooLarge | PatternError::InvalidSpan,
            ) => Self::ContentFilterStops(Box::new(error)),
            ContentFilterBuildError::Base(_) | ContentFilterBuildError::Pattern(_) => {
                Self::ContentFilterSkips(Box::new(error))
            }
        }
    }
}

impl RouterKindError {
    // a judge build only fails on its config, a ValueError in LiteLLM; Blocked comes from a call, never from a build
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        match self {
            Self::ContentFilterStops(_) => false,
            Self::ContentFilterSkips(_) | Self::Judge(_) | Self::JudgeMode { .. } => true,
        }
    }
}
