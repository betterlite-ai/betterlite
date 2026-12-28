use std::slice;

use betterlite_models::params::ParameterError;
use betterlite_models::params::classification::{
    EMBEDDING_STANDARD_NAMES, RESERVED_PARAMETER_NAMES,
};
use betterlite_provider::ollama_generate::embed::transform_embedding_request;
use betterlite_provider::operation::OperationError;
use betterlite_redact::structured::SensitiveDataMasker;

use super::{CallError, Extra, Json, Params, Providers};

pub(super) fn drop_explicit(args: &mut Extra) -> Result<Option<String>, serde_json::Error> {
    let dropped: Option<Vec<String>> =
        serde_json::from_value(serde_json::to_value(args.get("additional_drop_params"))?)?;
    let mut encoding = None;
    for name in dropped.unwrap_or_default() {
        if !EMBEDDING_STANDARD_NAMES.contains(&name.as_str()) {
            continue;
        }
        let removed = args.shift_remove(&name);
        // OpenAI resolves the original encoding argument again after optional parameter filtering.
        if name == "encoding_format"
            && let Some(Json::Text(format)) = removed
        {
            encoding = Some(format);
        }
    }
    Ok(encoding)
}

fn unsupported_standard(params: &Params, provider: &str) -> &'static [&'static str] {
    match provider {
        "openai"
            if !params.model.contains("text-embedding-3")
                && !params
                    .allowed_openai_params
                    .as_ref()
                    .is_some_and(|names| names.iter().any(|name| name == "dimensions")) =>
        {
            &["dimensions"]
        }
        "ollama" => &["user", "encoding_format"],
        "cohere" | "cohere_chat" => &["user"],
        "vertex_ai" if params.encoding_format.as_deref() == Some("base64") => {
            &["user", "encoding_format"]
        }
        "vertex_ai" => &["user"],
        _ => &[],
    }
}

impl Providers {
    pub(super) fn check_standard(
        &self,
        params: &mut Params,
        args: &mut Extra,
        provider: &str,
    ) -> Result<(), CallError> {
        let invalid = unsupported_standard(params, provider);
        let names = invalid
            .iter()
            .copied()
            .filter(|name| args.get(*name).is_some_and(|value| *value != Json::Null))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if names.is_empty() {
            return Ok(());
        }
        if self.drop_params || params.drop_params == Some(true) {
            for name in names {
                args.shift_remove(&name);
            }
            if provider == "openai" {
                params.dimensions = None;
            }
            return Ok(());
        }
        Err(CallError::from(Box::new(OperationError::Parameters {
            source: ParameterError::Unsupported {
                model: params.model.clone(),
                names,
            },
        })))
    }
}

pub(super) fn ollama_body(params: &Params, args: &Extra) -> Result<Extra, CallError> {
    const CONTROLS: &str = "metadata cache client caching headers azure_ad_token model_info max_parallel_requests rpm tpm max_budget budget_duration specific_deployment priority tags proxy_server_request user_config turn_off_message_logging extra_body";
    let masker = SensitiveDataMasker::default();
    let mut fields = args.clone();
    fields.retain(|name, value| {
        *value != Json::Null
            && !RESERVED_PARAMETER_NAMES.contains(&name.as_str())
            && !CONTROLS.split_whitespace().any(|control| control == name)
            && !name.starts_with("litellm_")
            && !name.starts_with("aws_")
            && !masker.is_sensitive_key(name, &[])
    });
    if let Some(options) = fields.shift_remove("options") {
        fields.shift_insert(0, "options".to_owned(), options);
    }
    let native = serde_json::from_value(serde_json::to_value(fields)?)?;
    let body = transform_embedding_request(&params.model, slice::from_ref(&params.input), &native)
        .map_err(Box::new)?;
    Ok(serde_json::from_value(serde_json::to_value(body)?)?)
}
