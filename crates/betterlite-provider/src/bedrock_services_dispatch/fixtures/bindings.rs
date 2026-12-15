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
use std::convert::Infallible;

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
    async fn bedrock_model_info(&self, _model: &str) -> Result<ModelInfo, Infallible> {
        Ok(ModelInfo {
            fields: IndexMap::new(),
        })
    }
}
#[async_trait::async_trait]
impl BatchFamilies for Probe {
    async fn anthropic_params(&self, _model: &str, _params: &Params) -> Result<Params, Failure> {
        Err(Failure::from("expected embeddings"))
    }
    async fn anthropic_body(
        &self,
        _model: &str,
        _messages: &[Json],
        _params: &Params,
    ) -> Result<Json, Failure> {
        Err(Failure::from("unexpected Claude call"))
    }
    async fn nova_body(
        &self,
        _model: &str,
        messages: &[Json],
        params: &Params,
    ) -> Result<Json, Failure> {
        let detail = format!(
            "embedding fixture received a Nova request with {} messages and {} options",
            messages.len(),
            params.len()
        );
        Err(Failure::from(detail))
    }
    async fn responses_to_chat(&self, _body: &Json) -> Result<Json, Failure> {
        Err(Failure::from("unexpected Responses conversion"))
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
    async fn supports_factory(&mut self, _request: &CapabilityRequest<'_>, _key: &str) -> bool {
        false
    }
    async fn declared_value_factory(
        &mut self,
        _request: &CapabilityRequest<'_>,
        _key: &str,
    ) -> Option<String> {
        None
    }
    async fn is_explicitly_disabled_factory(
        &mut self,
        _request: &CapabilityRequest<'_>,
        _key: &str,
    ) -> bool {
        false
    }
    async fn supports_response_schema(&mut self, _request: &CapabilityRequest<'_>) -> bool {
        false
    }
    fn catalogue_declares_default(&mut self) -> bool {
        false
    }
}
impl ResponsesCapabilities for Probe {
    async fn model_info(&mut self, _model: &str) -> ResponseInfo {
        ResponseInfo::Unavailable
    }
}
