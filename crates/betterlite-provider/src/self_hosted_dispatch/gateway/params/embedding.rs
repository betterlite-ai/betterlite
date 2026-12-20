use betterlite_context::embedding_optional_params::embedding_optional_params;
use betterlite_context::embedding_optional_params::request::EmbeddingRequest as ParamsRequest;
use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::error::MapperError;
use betterlite_context::non_default_params::filters::filter_out_litellm_params;
use betterlite_context::non_default_params::mapper::{DropPolicy, OptionalParamsMapper};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::embedding::{EmbeddingRequest, EncodingFormat};
use betterlite_openai::hosted_vllm;
use betterlite_openai::local_servers::lm_studio;
use betterlite_openai::openai_base_config::Object as OpenAiObject;
use betterlite_prompts::arguments::json::Object;
use indexmap::IndexMap;
use serde_json::Number;

use crate::operation::{EmbeddingOperation, OperationError};
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::logging;

use super::super::{dispatch_error, raised};

// main.py's default_params: never a provider argument, so a body field of this name stays out of the params
const EXCLUDED: &str = "user dimensions request_timeout api_base api_version api_key deployment_id \
    organization base_url default_headers timeout max_retries encoding_format aembedding \
    extra_headers";

// get_optional_params_embeddings for the member, over the body fields the route sent.
pub(crate) fn embedding_options(
    member: SelfHosted,
    operation: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<Object, OperationError> {
    let fields: IndexMap<String, JsonValue> = body::convert(operation.request.passthrough.clone())?;
    // the call's drop controls resolve against the deployment's, as get_optional_params takes them
    let (policy, call_drop) = body::parameter_policy(&fields, deployment)?;
    let kwargs: Params = body::convert(fields)?;
    let excluded: Vec<&str> = EXCLUDED.split_whitespace().collect();
    // the three controls are named arguments of get_optional_params_embeddings, never provider kwargs
    let mut filtered = filter_out_litellm_params(&kwargs, &excluded);
    filtered.retain(|key, _value| {
        !matches!(
            key.as_str(),
            "drop_params" | "additional_drop_params" | "allowed_openai_params"
        )
    });
    let passed = passed_params(&operation.request, &deployment.model, &filtered);
    let config = EmbeddingConfig { member };
    let (provider_config, mapper): (
        Option<&dyn OptionalParamsMapper>,
        Option<&dyn OptionalParamsMapper>,
    ) = if matches!(member, SelfHosted::HostedVllm | SelfHosted::Triton) {
        (Some(&config), None)
    } else if matches!(member, SelfHosted::LmStudio) {
        (None, Some(&config))
    } else {
        (None, None)
    };
    let params = embedding_optional_params(&ParamsRequest {
        model: &deployment.model,
        custom_llm_provider: member.slug(),
        passed_params: &passed,
        special_params: &filtered,
        additional_drop_params: &policy.additional_drop_params,
        allowed_openai_params: &policy.allowed_openai_params,
        drop_policy: DropPolicy {
            drop_params: Some(call_drop),
            litellm_drop_params: deployment.global_drop_params,
        },
        provider_config,
        mapper,
        supported: None,
    })
    .map_err(|error| raised(Some(error.status_code()), error.to_string()))?;
    logging::convert(&params).map_err(dispatch_error)
}

// LiteLLM's named arguments of get_optional_params_embeddings, added to the kwargs it was handed.
fn passed_params(request: &EmbeddingRequest, model: &str, filtered: &Params) -> Params {
    let mut passed = filtered.clone();
    passed.insert(String::from("model"), JsonValue::Text(model.to_owned()));
    if let Some(user) = &request.user {
        passed.insert(String::from("user"), JsonValue::Text(user.clone()));
    }
    if let Some(dimensions) = request.dimensions {
        passed.insert(
            String::from("dimensions"),
            JsonValue::Number(Number::from(dimensions)),
        );
    }
    if let Some(format) = request.encoding_format {
        passed.insert(
            String::from("encoding_format"),
            JsonValue::Text(encoding_text(format)),
        );
    }
    passed
}

fn encoding_text(format: EncodingFormat) -> String {
    match format {
        EncodingFormat::Float => String::from("float"),
        EncodingFormat::Base64 => String::from("base64"),
    }
}

// The embedding configs get_optional_params_embeddings asks a member for: hosted_vllm maps its names, lm_studio lists none.
struct EmbeddingConfig {
    member: SelfHosted,
}

impl OptionalParamsMapper for EmbeddingConfig {
    fn supported_openai_params(&self, _model: &str) -> Vec<String> {
        if matches!(self.member, SelfHosted::HostedVllm) {
            return hosted_vllm::embedding::SUPPORTED_OPENAI_PARAMS
                .iter()
                .map(|name| (*name).to_owned())
                .collect();
        }
        if matches!(self.member, SelfHosted::LmStudio) {
            return lm_studio::EMBEDDING_SUPPORTED_PARAMS
                .iter()
                .map(|name| (*name).to_owned())
                .collect();
        }
        Vec::new()
    }

    fn map_openai_params(
        &self,
        non_default_params: &Params,
        optional_params: Params,
        _model: &str,
        _drop_params: bool,
    ) -> Result<Params, MapperError> {
        if !matches!(self.member, SelfHosted::HostedVllm) {
            return Ok(optional_params);
        }
        let requested: OpenAiObject =
            body::convert(non_default_params.clone()).map_err(|error| mapper_error(&error))?;
        let mut existing: OpenAiObject =
            body::convert(optional_params).map_err(|error| mapper_error(&error))?;
        hosted_vllm::embedding::map_openai_params(&requested, &mut existing);
        body::convert(existing).map_err(|error| mapper_error(&error))
    }
}

fn mapper_error(error: &OperationError) -> MapperError {
    MapperError {
        status_code: 500,
        message: error.to_string(),
    }
}
