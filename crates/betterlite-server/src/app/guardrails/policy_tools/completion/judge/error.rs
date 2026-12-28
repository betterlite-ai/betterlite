use std::sync::Arc;

use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::router_completion::types::RouterError;
use betterlite_server_inference::judge_targets::error::JudgeDispatchError;
use betterlite_server_inference::keyword_arguments::RepeatedKeyword;
use thiserror::Error;

use crate::app::inference::completion_target::SetupError;
use crate::app::inference::router_completion::RouterPortError;

// What fails between a judge call and its answer body; the dispatcher keeps only its text
#[derive(Debug, Error)]
pub(super) enum JudgeFault {
    #[error(transparent)]
    RouterSetup(Arc<RouterPortError>),
    #[error(transparent)]
    SdkSetup(Arc<SetupError>),
    #[error(transparent)]
    Router(Box<RouterError>),
    #[error(transparent)]
    Sdk(Box<CallError>),
    #[error("the judge model answered with a stream")]
    Streamed,
    #[error(transparent)]
    Arguments(RepeatedKeyword),
}

impl From<JudgeFault> for JudgeDispatchError {
    fn from(fault: JudgeFault) -> Self {
        Self {
            message: fault.to_string(),
        }
    }
}
