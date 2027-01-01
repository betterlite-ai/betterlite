use betterlite_core::api::responses_parameters::nested::apply_nested_drop_params;
use betterlite_openai::completion_chat_bridge::{chat_request, overrides};
use betterlite_openai::request::EmbeddingRow;
use betterlite_openai::text_completion_execution::http::headers::TextHeaders;
use betterlite_openai::text_completion_execution::request::LISTS;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_provider::openai_dispatch::headers::{checked_input, merged_request};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::{Provider, embedding::Adapter};
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_server_management::health_probe_modes::error::HealthProbeError;

use super::{
    Body, Json, JsonObject, ProbeLog, ProviderCall, REDACTED, protected, transcode, visible,
};
use crate::routes::embeddings::parse_request;
use crate::state::health::native::unclassified;

pub(super) fn resolve(
    log: &mut ProbeLog,
    call: &ProviderCall<'_>,
    bridged: bool,
) -> Result<Body, HealthProbeError> {
    let provider = Provider::slug(&call.row);
    if provider == "azure" {
        log.headers = azure_headers(call, bridged);
        if !bridged {
            log.base.clear();
        }
    } else if bridged {
        log.headers
            .insert("Authorization".to_owned(), Json::Text(REDACTED.to_owned()));
    }
    if !bridged {
        return embedding(log, call, provider);
    }
    let request: CompletionRequest = transcode(&call.fields).map_err(unclassified)?;
    let options = transcode(&request.passthrough).map_err(unclassified)?;
    let globals = &call.server.azure_runtime.composition.globals;
    let headers = TextHeaders::prepare(&request, &options, provider, globals.headers.as_ref())
        .map_err(unclassified)?;
    log.extra = protected(&headers.merged);
    if !matches!(provider, "openai" | "azure") {
        return Ok(Body::Wire);
    }

    let mut chat = chat_request(&request).map_err(unclassified)?;
    chat.model = Some(Deployment::from_chat(&call.row).model);
    let drops = &call.row.drop_policy.additional_drop_params;
    let mut fields = transcode(&chat).map_err(unclassified)?;
    overrides::merge_extras(&mut fields, drops);
    if request.stream.is_none() {
        fields.shift_remove("stream");
    }
    for control in LISTS.into_iter().chain(["base_model"]) {
        fields.shift_remove(control);
    }
    fields.retain(|name, _| !drops.contains(name));
    let params = transcode(&fields).map_err(unclassified)?;
    let filtered = apply_nested_drop_params(params, drops).map_err(unclassified)?;
    transcode(&filtered).map(Body::Sdk).map_err(unclassified)
}

fn azure_headers(call: &ProviderCall<'_>, bridged: bool) -> JsonObject {
    let globals = &call.server.azure_runtime.composition.globals;
    let environment = &call.server.shared.environment;
    let configured = |name: &str| environment.get(name).is_some_and(|value| !value.is_empty());
    let key = call.row.api_key.is_some()
        || globals.api_key.is_some()
        || globals.azure_key.is_some()
        || configured("AZURE_API_KEY")
        || (bridged && configured("AZURE_OPENAI_API_KEY"));
    let args = &call.request.args;
    let supplied = text(args, "azure_ad_token");
    let token = if bridged && let Some(Json::Object(body)) = args.get("extra_body") {
        text(body, "azure_ad_token").or(supplied)
    } else {
        supplied
    };
    let has_token = token.is_some_and(|value| !value.is_empty()) || configured("AZURE_AD_TOKEN");
    let secret = Json::Text(REDACTED.to_owned());
    let api_key = if key { secret.clone() } else { Json::Null };
    let ad_token = if has_token { secret } else { Json::Null };
    JsonObject::from([
        ("api_key".to_owned(), api_key),
        ("azure_ad_token".to_owned(), ad_token),
    ])
}

fn embedding(
    log: &mut ProbeLog,
    call: &ProviderCall<'_>,
    provider: &str,
) -> Result<Body, HealthProbeError> {
    let bytes = serde_json::to_vec(&call.fields).map_err(unclassified)?;
    let request = parse_request(&bytes).map_err(unclassified)?;
    let (merged, transport) =
        merged_request(&request, EmbeddingRow::default()).map_err(unclassified)?;
    log.extra = transport
        .caller
        .iter()
        .map(|(name, value)| visible(name, value))
        .collect();
    if !matches!(provider, "openai" | "azure") {
        let adapter = Adapter::select(&call.row, &call.server.executor.model_cost);
        let signed = matches!(adapter, Some((Adapter::Bedrock, _)));
        return Ok(if signed { Body::Signed } else { Body::Wire });
    }
    let mut deployment = Deployment::from_chat(&call.row);
    deployment.regional = call.server.regional_runtime.runtime.as_ref().ok().cloned();
    let mut checked = checked_input(merged, provider, &deployment, false).map_err(unclassified)?;
    checked.model = Some(deployment.model);
    for key in ["api_version", "timeout", "max_retries"] {
        checked.passthrough.shift_remove(key);
    }
    transcode(&checked).map(Body::Sdk).map_err(unclassified)
}
