use std::collections::BTreeSet;

use betterlite_context::owned_parameter_names::{INTERNAL_KWARG_PREFIX, owned_names};
use betterlite_models::decisions::Json;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest};
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_sdk::call_setup::RequestMap;

use crate::routes::embeddings::parse_request;

pub(in crate::shared_ports) fn routed_request(
    args: &RequestMap,
) -> Result<EmbeddingRequest, EmbeddingError> {
    let masker = SensitiveDataMasker::default();
    let owned: BTreeSet<_> = owned_names().into_iter().collect();
    let fields = args.iter().filter(|(name, _)| {
        !owned.contains(name)
            && !name.starts_with(INTERNAL_KWARG_PREFIX)
            && !matches!(
                name.as_str(),
                "timeout"
                    | "extra_headers"
                    | "organization"
                    | "base_url"
                    | "deployment_id"
                    | "drop_params"
                    | "additional_drop_params"
            )
            && !masker.is_sensitive_key(name, &[])
    });
    let body: RequestMap = fields
        .map(|(name, value)| (name.clone(), provider_value(value, &masker)))
        .collect();
    let bytes = serde_json::to_vec(&body).map_err(|source| EmbeddingError::Body { source })?;
    parse_request(&bytes)
}

fn provider_value(value: &Json, masker: &SensitiveDataMasker) -> Json {
    match value {
        Json::Object(fields) => Json::Object(
            fields
                .iter()
                .filter(|(name, _)| {
                    !matches!(name.as_str(), "headers" | "extra_headers")
                        && !masker.is_sensitive_key(name, &[])
                })
                .map(|(name, field)| (name.clone(), provider_value(field, masker)))
                .collect(),
        ),
        Json::List(items) => Json::List(
            items
                .iter()
                .map(|item| provider_value(item, masker))
                .collect(),
        ),
        Json::Null | Json::Text(_) | Json::Number(_) | Json::Bool(_) => value.clone(),
    }
}
