use std::sync::{Arc, Mutex};

use betterlite_config::types::Config;
use betterlite_context::call_context::CallContext;
use betterlite_core::dispatch::{Dispatch, error::DispatchError};
use betterlite_core::operation::{CallResult, Operation};
use betterlite_core::xai_mistral::{NativeError, dispatch};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::xai_realtime::normalizer::XaiRealtimeNormalizer;

use crate::operation::{OperationError, OperationResult};
use crate::prepared::PreparedChat;
use crate::prepared::deployment::Deployment;
use crate::provider::Adapter as _;

use super::{XaiMistral, failure};

// the xAI discovery plan or one native action B678's dispatcher executes
#[derive(Debug, Clone)]
pub enum XaiMistralRequest {
    Models,
    Native(Box<dispatch::Action>),
}

// the adapter sends the HTTP plans itself; a native action belongs to the dispatcher
#[derive(Debug, Clone)]
pub enum XaiMistralPrepared {
    Http(Box<XaiMistralHttp>),
    Native(Box<dispatch::Action>),
}

#[derive(Debug, Clone)]
pub struct XaiMistralHttp {
    pub(super) chat: Box<PreparedChat>,
    pub(super) xai: bool,
    pub(super) stream: bool,
    // the call selected xAI OAuth credentials instead of an API key
    pub(super) auth: XaiMistralAuth,
    pub(super) search: Option<String>,
    pub(super) failure: Option<Arc<failure::Failure>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XaiMistralAuth {
    ApiKey,
    OAuth,
}

impl From<bool> for XaiMistralAuth {
    fn from(oauth: bool) -> Self {
        if oauth { Self::OAuth } else { Self::ApiKey }
    }
}

pub enum XaiMistralResult {
    Models(Vec<String>),
    // B678's answer for a file, batch, realtime or OCR action
    Native(Box<dispatch::Result>),
}

// the runtime the executing request hands a native action
pub struct XaiMistralRuntime {
    pub config: Config,
    pub client: ProxiedClient,
    pub limits: WireDecodeLimits,
    pub normalizer: Option<XaiRealtimeNormalizer>,
}

impl XaiMistralPrepared {
    // only an xAI chat plan holds a failure record, since _complete_xai is the one handler that posts it
    pub(crate) fn post_failure(&self, error: &OperationError, logging: &Mutex<LoggingState>) {
        let Self::Http(plan) = self else {
            return;
        };
        if let Some(record) = &plan.failure {
            record.post(error, logging);
        }
    }

    pub async fn execute_native<Metadata, Client>(
        self,
        dispatch: &Dispatch,
        deployment: &Deployment,
        runtime: XaiMistralRuntime,
        context: &CallContext<'_, Metadata, Client>,
    ) -> Result<OperationResult, DispatchError>
    where
        Metadata: Sync,
        Client: Sync,
    {
        let Self::Native(action) = self else {
            return Err(DispatchError::from(NativeError::Unsupported));
        };
        let request = dispatch::Request {
            call_id: context.view().state.id.to_string(),
            model_id: deployment
                .model_id
                .clone()
                .ok_or(NativeError::Unsupported)?,
            config: Some(runtime.config),
            client: Some(runtime.client),
            limits: Some(runtime.limits),
            normalizer: runtime.normalizer,
            action: *action,
        };
        let operation = Operation::XaiMistralNative(Box::new(request));
        let CallResult::XaiMistralNative(result) = dispatch.execute(operation, context).await?
        else {
            return Err(DispatchError::from(NativeError::Unsupported));
        };
        Ok(OperationResult::XaiMistral(XaiMistralResult::Native(
            Box::new(result),
        )))
    }

    // the HTTP plan this adapter sends, or the typed error naming the dispatcher's action
    pub(super) fn http(&self) -> Result<&XaiMistralHttp, OperationError> {
        match self {
            Self::Http(plan) => Ok(plan),
            Self::Native(action) => Err(native_error(action)),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum NativeKind {
    Ocr,
    Realtime,
    Files,
    Batches,
    XaiBatches,
}

impl NativeKind {
    pub(super) const fn of(action: &dispatch::Action) -> Self {
        match action {
            dispatch::Action::Ocr(_) => Self::Ocr,
            dispatch::Action::RealtimeSession(_) | dispatch::Action::RealtimeEvent { .. } => {
                Self::Realtime
            }
            dispatch::Action::Upload(_)
            | dispatch::Action::Delete(_)
            | dispatch::Action::List(_)
            | dispatch::Action::ReadFile(_)
            | dispatch::Action::ReadContent(_)
            | dispatch::Action::ReadCollection => Self::Files,
            dispatch::Action::CreateBatch(_) | dispatch::Action::RetrieveBatch(_) => Self::Batches,
            dispatch::Action::CancelBatch(_)
            | dispatch::Action::ListBatches { .. }
            | dispatch::Action::BatchResults(_) => Self::XaiBatches,
        }
    }

    const fn operation(self) -> &'static str {
        match self {
            Self::Ocr => "ocr",
            Self::Realtime => "realtime",
            Self::Files => "files",
            Self::Batches | Self::XaiBatches => "batches",
        }
    }

    pub(super) fn served_by(self, slug: &str) -> bool {
        match self {
            Self::Ocr => slug == "mistral",
            Self::Realtime | Self::XaiBatches => slug == "xai",
            Self::Files | Self::Batches => matches!(slug, "xai" | "mistral"),
        }
    }
}

pub(super) fn native_error(action: &dispatch::Action) -> OperationError {
    OperationError::UnsupportedOperation {
        provider: XaiMistral::NAME.to_owned(),
        operation: NativeKind::of(action).operation().to_owned(),
    }
}
