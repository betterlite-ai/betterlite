use super::Probe;
use betterlite_bedrock::{
    aws_settings::sources::Credentials,
    batch_records::families::{BatchFamilies, Failure, Params},
    bedrock_model_capabilities::ModelInfoLookup,
};
use betterlite_core::api::file_contracts::is_batch_jsonl_file;
use betterlite_models::{
    decisions::Json, full_model_metadata::record::ModelInfo,
    model_capability_predicates::CapabilityRequest,
};
use betterlite_openai::{
    reasoning_models::ReasoningCapabilities,
    response_params::capabilities::{ModelInfo as ResponseInfo, ResponsesCapabilities},
};
use indexmap::IndexMap;
use secrecy::SecretString;
use std::{convert::Infallible, future::ready};

impl Probe {
    #[must_use]
    pub fn identity() -> Credentials {
        let access_key_id = SecretString::from("AKIDEXAMPLE");
        Credentials {
            access_key_id,
            secret_access_key: SecretString::from("fixture-private"),
            session_token: None,
        }
    }
}
impl ModelInfoLookup for Probe {
    type Error = Infallible;
    fn bedrock_model_info(
        &self,
        _model: &str,
    ) -> impl Future<Output = Result<ModelInfo, Infallible>> + Send {
        ready(Ok(ModelInfo {
            fields: IndexMap::new(),
        }))
    }
}

const EMBEDDINGS_ONLY: &str = "batch fixture accepts embedding records only";

#[async_trait::async_trait]
impl BatchFamilies for Probe {
    async fn anthropic_params(&self, _: &str, _: &Params) -> Result<Params, Failure> {
        Err(Failure::from(EMBEDDINGS_ONLY))
    }

    async fn anthropic_body(&self, _: &str, _: &[Json], _: &Params) -> Result<Json, Failure> {
        Err(Failure::from(EMBEDDINGS_ONLY))
    }

    async fn nova_body(&self, _: &str, _: &[Json], _: &Params) -> Result<Json, Failure> {
        Err(Failure::from(EMBEDDINGS_ONLY))
    }

    async fn responses_to_chat(&self, _: &Json) -> Result<Json, Failure> {
        Err(Failure::from(EMBEDDINGS_ONLY))
    }

    fn is_batch_jsonl(
        &self,
        purpose: Option<&str>,
        content_type: Option<&str>,
        body: Option<&[u8]>,
    ) -> bool {
        is_batch_jsonl_file(purpose, content_type, body)
    }
}
impl ReasoningCapabilities for Probe {
    fn supports_factory(
        &mut self,
        _request: &CapabilityRequest<'_>,
        _key: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }
    fn declared_value_factory(
        &mut self,
        _request: &CapabilityRequest<'_>,
        _key: &str,
    ) -> impl Future<Output = Option<String>> + Send {
        ready(None)
    }
    fn is_explicitly_disabled_factory(
        &mut self,
        _request: &CapabilityRequest<'_>,
        _key: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }
    fn supports_response_schema(
        &mut self,
        _request: &CapabilityRequest<'_>,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }
    fn catalogue_declares_default(&mut self) -> bool {
        false
    }
}
impl ResponsesCapabilities for Probe {
    fn model_info(&mut self, _model: &str) -> impl Future<Output = ResponseInfo> + Send {
        ready(ResponseInfo::Unavailable)
    }
}
