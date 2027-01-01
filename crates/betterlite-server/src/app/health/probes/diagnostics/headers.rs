use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::request::passthrough_headers;
use betterlite_openai::text_completion_execution::http::headers::TextHeaders;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_server_management::health_probe_modes::error::HealthProbeError;

use super::{Json, JsonObject, ProviderCall, REDACTED, protected, transcode, visible};
use crate::state::health::native::unclassified;

pub(super) fn extra(
    call: &ProviderCall<'_>,
    provider: &str,
    bridged: bool,
) -> Result<JsonObject, HealthProbeError> {
    if !bridged {
        let fields = ["headers", "extra_headers"]
            .into_iter()
            .filter_map(|name| Some((name.to_owned(), call.fields.get(name)?.clone())))
            .collect();
        let merged = passthrough_headers(&fields, None, [None, None]).map_err(unclassified)?;
        return Ok(merged
            .iter()
            .map(|(name, value)| visible(name, value))
            .collect());
    }
    let request: CompletionRequest = transcode(&call.fields).map_err(unclassified)?;
    let options = transcode(&request.passthrough).map_err(unclassified)?;
    let globals = &call.server.azure_runtime.composition.globals;
    let headers = TextHeaders::prepare(&request, &options, provider, globals.headers.as_ref())
        .map_err(unclassified)?;
    Ok(protected(&headers.merged))
}

pub(super) fn azure(call: &ProviderCall<'_>, bridged: bool) -> JsonObject {
    let globals = &call.server.azure_runtime.composition.globals;
    let environment = &call.server.shared.environment;
    let configured = |name: &str| environment.get(name).is_some_and(|value| !value.is_empty());
    let key = call.row.api_key.is_some()
        || globals.api_key.is_some()
        || globals.azure_key.is_some()
        || configured("AZURE_API_KEY")
        || (bridged && configured("AZURE_OPENAI_API_KEY"));
    let supplied = text(&call.request.args, "azure_ad_token");
    // The top-level credential travels separately from the bridge's filtered extra_body.
    let drops = &call.row.drop_policy.additional_drop_params;
    let dropped = drops.iter().any(|name| {
        matches!(
            name.as_str(),
            "azure_ad_token" | "extra_body.azure_ad_token"
        )
    });
    let token = match (bridged, call.fields.get("extra_body")) {
        (false, _) => supplied,
        (true, Some(body)) if !dropped => body
            .get("azure_ad_token")
            .and_then(JsonValue::as_str)
            .or(supplied),
        (true, _) => None,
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
