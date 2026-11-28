use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::relay::comprehend_medical::ComprehendMedicalInput;
use betterlite_core::relay::typesafe::TypesafePassthroughInput;
use betterlite_models::decisions::Json;
use rust_decimal::Decimal;

use super::super::branch::ProviderBranch;
use super::super::error::ProviderLogError;
use super::super::handler::{ProviderLogHandler, ProviderLogOutcome};
use super::super::input::ProviderLogInput;
use super::super::shaping::body;
use super::Leaves;
use super::leaves::{AzureSpeechArguments, TranscribeArguments};
use crate::pass_through_logging::tinyfish::billing::BlockingRun;

// Comprehend Medical's handler reads the request headers and the request body, never the response body.
pub(crate) struct ComprehendMedicalAdapter {
    leaves: Arc<dyn Leaves>,
}

impl ComprehendMedicalAdapter {
    #[must_use]
    pub(crate) fn new(leaves: Arc<dyn Leaves>) -> Self {
        Self { leaves }
    }
}

#[async_trait]
impl ProviderLogHandler for ComprehendMedicalAdapter {
    async fn handle(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        let ProviderLogInput {
            logging_obj,
            request_body,
            request_headers,
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            kwargs,
            ..
        } = input;
        let request = Json::Object(body::object_from_map(request_body).map_err(|source| {
            ProviderLogError::handler(ProviderBranch::ComprehendMedical, source)
        })?);
        self.leaves.comprehend_medical(ComprehendMedicalInput {
            logging_obj,
            request_headers,
            request_body: &request,
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            kwargs,
        })
    }
}

// TinyFish's handler takes the body as an object or None, never an empty object.
pub(crate) struct TinyfishAdapter {
    leaves: Arc<dyn Leaves>,
}

impl TinyfishAdapter {
    #[must_use]
    pub(crate) fn new(leaves: Arc<dyn Leaves>) -> Self {
        Self { leaves }
    }
}

#[async_trait]
impl ProviderLogHandler for TinyfishAdapter {
    async fn handle(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        let ProviderLogInput {
            logging_obj,
            result,
            response_body,
            kwargs,
            ..
        } = input;
        let body = body::optional_object_body(response_body.as_ref())
            .map_err(|source| ProviderLogError::handler(ProviderBranch::Tinyfish, source))?;
        let value = body.map(Json::Object);
        self.leaves.tinyfish(BlockingRun {
            logging_obj,
            response_body: value.as_ref(),
            result,
            kwargs: &kwargs,
        })
    }
}

// Azure Speech's handler takes the response bytes as they are; the uploaded audio is never the JSON request body.
pub(crate) struct AzureSpeechAdapter {
    leaves: Arc<dyn Leaves>,
}

impl AzureSpeechAdapter {
    #[must_use]
    pub(crate) fn new(leaves: Arc<dyn Leaves>) -> Self {
        Self { leaves }
    }
}

#[async_trait]
impl ProviderLogHandler for AzureSpeechAdapter {
    async fn handle(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        let ProviderLogInput {
            logging_obj,
            response,
            url_route,
            result,
            kwargs,
            ..
        } = input;
        self.leaves.azure_speech(AzureSpeechArguments {
            logging_obj,
            url_route,
            response_body: body::body_bytes(&response.body),
            request_body: None,
            result,
            kwargs: &kwargs,
        })
    }
}

// Transcribe's handler reads the request headers and body; its response cost defaults to zero like LiteLLM's.
pub(crate) struct TranscribeAdapter {
    leaves: Arc<dyn Leaves>,
}

impl TranscribeAdapter {
    #[must_use]
    pub(crate) fn new(leaves: Arc<dyn Leaves>) -> Self {
        Self { leaves }
    }
}

#[async_trait]
impl ProviderLogHandler for TranscribeAdapter {
    async fn handle(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        let ProviderLogInput {
            logging_obj,
            request_headers,
            request_body,
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            kwargs,
            ..
        } = input;
        self.leaves.transcribe(TranscribeArguments {
            logging_obj,
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            request_headers,
            request_body,
            response_cost: Decimal::ZERO,
            kwargs,
        })
    }
}

// Typesafe's handler reads the object body, the request body and the provider, which is "" when absent.
pub(crate) struct TypesafeAdapter {
    leaves: Arc<dyn Leaves>,
}

impl TypesafeAdapter {
    #[must_use]
    pub(crate) fn new(leaves: Arc<dyn Leaves>) -> Self {
        Self { leaves }
    }
}

#[async_trait]
impl ProviderLogHandler for TypesafeAdapter {
    async fn handle(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        let ProviderLogInput {
            logging_obj,
            request_body,
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            response_body,
            custom_llm_provider,
            kwargs,
            ..
        } = input;
        let parsed_body = Json::Object(
            body::object_body(response_body.as_ref())
                .map_err(|source| ProviderLogError::handler(ProviderBranch::Typesafe, source))?,
        );
        let request = Json::Object(
            body::object_from_map(request_body)
                .map_err(|source| ProviderLogError::handler(ProviderBranch::Typesafe, source))?,
        );
        self.leaves.typesafe(&TypesafePassthroughInput {
            logging_obj,
            response_body: &parsed_body,
            request_body: &request,
            custom_llm_provider: custom_llm_provider.unwrap_or_default(),
            url_route,
            result,
            start_time,
            end_time,
            cache_hit,
            kwargs,
        })
    }
}
