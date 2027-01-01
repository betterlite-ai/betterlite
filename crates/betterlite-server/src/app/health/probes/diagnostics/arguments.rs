use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_parameters::nested::apply_nested_drop_params;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::completion_chat_bridge::{chat_request, overrides};
use betterlite_openai::request::EmbeddingRow;
use betterlite_openai::text_completion_execution::http::headers::TextHeaders;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_provider::openai_dispatch::headers::{checked_input, merged_request};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::embedding::Adapter;
use betterlite_redact::structured::REDACTED;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_server_management::health_probe_modes::error::HealthProbeError;

use super::{Body, ProbeLog, protected, visible};
use crate::app::inference::router_calls::text_executors::ProviderCall;
use crate::routes::embeddings::parse_request;
use crate::state::health::native::unclassified;

pub(super) fn resolve(
    log: &mut ProbeLog,
    call: &ProviderCall<'_>,
    provider: &str,
    bridged: bool,
) -> Result<Body, HealthProbeError> {
    let sdk = matches!(provider, "openai" | "azure");
    if provider == "azure" {
        log.headers = azure_headers(call, bridged);
        if !bridged {
            log.base.clear();
        }
    } else if bridged {
        log.headers
            .insert("Authorization".to_owned(), Json::Text(REDACTED.to_owned()));
    }
    if bridged {
        let request: CompletionRequest = transcode(&call.fields).map_err(unclassified)?;
        let params = transcode(&request.passthrough).map_err(unclassified)?;
        let globals = &call.server.azure_runtime.composition.globals;
        let headers = TextHeaders::prepare(&request, &params, provider, globals.headers.as_ref())
            .map_err(unclassified)?;
        log.extra = protected(&headers.merged);
        if sdk {
            return chat(call, &request).map(Body::Sdk);
        }
    } else if sdk {
        return embedding(log, call, provider).map(Body::Sdk);
    }
    Ok(wire(log, call, bridged))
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
    let credential = |present| {
        if present {
            Json::Text(REDACTED.to_owned())
        } else {
            Json::Null
        }
    };
    JsonObject::from([
        ("api_key".to_owned(), credential(key)),
        ("azure_ad_token".to_owned(), credential(has_token)),
    ])
}

fn chat(
    call: &ProviderCall<'_>,
    request: &CompletionRequest,
) -> Result<JsonObject, HealthProbeError> {
    let mut chat = chat_request(request).map_err(unclassified)?;
    chat.model = Some(Deployment::from_chat(&call.row).model);
    let drops = &call.row.drop_policy.additional_drop_params;
    let mut fields = transcode(&chat).map_err(unclassified)?;
    overrides::merge_extras(&mut fields, drops);
    if request.stream.is_none() {
        fields.shift_remove("stream");
    }
    let controls = [
        "allowed_openai_params",
        "additional_drop_params",
        "base_model",
    ];
    fields.retain(|name, _| !drops.contains(name) && !controls.contains(&name.as_str()));
    let params = transcode(&fields).map_err(unclassified)?;
    let filtered = apply_nested_drop_params(params, drops).map_err(unclassified)?;
    transcode(&filtered).map_err(unclassified)
}

fn embedding(
    log: &mut ProbeLog,
    call: &ProviderCall<'_>,
    provider: &str,
) -> Result<JsonObject, HealthProbeError> {
    let bytes = serde_json::to_vec(&call.fields).map_err(unclassified)?;
    let request = parse_request(&bytes).map_err(unclassified)?;
    let (merged, transport) =
        merged_request(&request, EmbeddingRow::default()).map_err(unclassified)?;
    let mut deployment = Deployment::from_chat(&call.row);
    deployment.regional = call.server.regional_runtime.runtime.as_ref().ok().cloned();
    let mut checked = checked_input(merged, provider, &deployment, false).map_err(unclassified)?;
    checked.model = Some(deployment.model);
    for key in ["api_version", "timeout", "max_retries"] {
        checked.passthrough.shift_remove(key);
    }
    log.extra = transport
        .caller
        .iter()
        .map(|(name, value)| visible(name, value))
        .collect();
    transcode(&checked).map_err(unclassified)
}

fn wire(log: &mut ProbeLog, call: &ProviderCall<'_>, bridged: bool) -> Body {
    let object = |key: &str| call.fields.get(key)?.as_object();
    if !bridged {
        log.extra = ["headers", "extra_headers"]
            .into_iter()
            .filter_map(object)
            .flatten()
            .filter_map(|(name, value)| Some(visible(name, value.as_str()?)))
            .collect();
        let adapter = Adapter::select(&call.row, &call.server.executor.model_cost);
        if matches!(adapter, Some((Adapter::Bedrock, _))) {
            return Body::Signed;
        }
    }
    let args = &call.request.args;
    let mut overrides = Vec::new();
    for (key, _) in object("extra_body").into_iter().flatten() {
        let initial = call.fields.get(key).and_then(|_| args.get(key));
        overrides.push((key.clone(), initial.cloned()));
    }
    Body::Wire(overrides)
}
