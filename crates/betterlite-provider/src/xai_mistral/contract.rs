use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_core::operation::Operation;
use betterlite_core::xai_mistral::dispatch;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::xai_realtime::normalizer::XaiRealtimeNormalizer;

use crate::operation::OperationError;
use crate::prepared::PreparedChat;
use crate::prepared::deployment::Deployment;
use crate::provider::Adapter;

use super::XaiMistral;
use super::failure;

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

impl XaiMistralResult {
    #[must_use]
    pub fn native(result: dispatch::Result) -> Self {
        Self::Native(Box::new(result))
    }
}

// the runtime the executing request hands a native action
pub struct XaiMistralRuntime {
    pub config: Config,
    pub client: ProxiedClient,
    pub limits: WireDecodeLimits,
}

impl XaiMistralPrepared {
    pub(super) fn post_failure(&self, error: &OperationError) {
        let Self::Http(plan) = self else {
            return;
        };
        if let Some(log) = &plan.failure {
            log.post(error);
        }
    }

    // a native plan becomes B678's executable operation; an HTTP plan answers None
    #[must_use]
    pub fn native_operation(
        &self,
        call_id: &str,
        deployment: &Deployment,
        runtime: XaiMistralRuntime,
        normalizer: Option<XaiRealtimeNormalizer>,
    ) -> Option<Operation> {
        let Self::Native(action) = self else {
            return None;
        };
        let request = dispatch::Request {
            call_id: call_id.to_owned(),
            model_id: deployment.model_id.clone()?,
            config: Some(runtime.config),
            client: Some(runtime.client),
            limits: Some(runtime.limits),
            normalizer,
            action: action.as_ref().clone(),
        };
        Some(Operation::XaiMistralNative(Box::new(request)))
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
enum NativeKind {
    Ocr,
    Realtime,
    Files,
    Batches,
}

impl NativeKind {
    fn of(action: &dispatch::Action) -> Self {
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
            dispatch::Action::CreateBatch(_)
            | dispatch::Action::RetrieveBatch(_)
            | dispatch::Action::CancelBatch(_)
            | dispatch::Action::ListBatches { .. }
            | dispatch::Action::BatchResults(_) => Self::Batches,
        }
    }

    fn operation(self) -> &'static str {
        match self {
            Self::Ocr => "ocr",
            Self::Realtime => "realtime",
            Self::Files => "files",
            Self::Batches => "batches",
        }
    }

    fn served_by(self, slug: &str) -> bool {
        match self {
            Self::Ocr => slug == "mistral",
            Self::Realtime => slug == "xai",
            Self::Files | Self::Batches => matches!(slug, "xai" | "mistral"),
        }
    }
}

// LiteLLM serves files and batches from both providers, realtime only from xAI and OCR only from Mistral
pub(super) fn serves(slug: &str, action: &dispatch::Action) -> bool {
    NativeKind::of(action).served_by(slug)
}

pub(super) fn native_error(action: &dispatch::Action) -> OperationError {
    OperationError::UnsupportedOperation {
        provider: XaiMistral::NAME.to_owned(),
        operation: NativeKind::of(action).operation().to_owned(),
    }
}
