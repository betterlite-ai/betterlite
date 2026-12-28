use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Headers;
use betterlite_provider::azure_dispatch::call::Credentials;
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::field_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use serde::de::DeserializeOwned;

pub(super) fn credentials(
    deployment: &ChatDeployment,
    args: &RequestMap,
) -> Result<Option<Credentials>, GenericError> {
    if !matches!(Provider::slug(deployment), "azure" | "azure_text") {
        return Ok(None);
    }
    Ok(Some(Credentials {
        api_base: None,
        api_version: argument(args, "api_version")?,
        api_key: None,
        headers: routed_headers(args, "headers")?,
        extra_headers: routed_headers(args, "extra_headers")?,
        max_retries: None,
        extra_body: None,
        azure_ad_token: argument(args, "azure_ad_token")?,
        base_model: None,
        timeout: None,
    }))
}

fn argument<T>(args: &RequestMap, name: &str) -> Result<Option<T>, GenericError>
where
    T: DeserializeOwned,
{
    args.get(name)
        .map(|value| serde_json::to_value(value).and_then(serde_json::from_value))
        .transpose()
        .map(Option::flatten)
        .map_err(|_source| GenericError::from(field_error(name, "well formed").class))
}

fn routed_headers(args: &RequestMap, name: &str) -> Result<Option<Headers>, GenericError> {
    let headers: Option<Headers> = argument(args, name)?;
    Ok(headers.map(|fields| {
        fields
            .into_iter()
            .map(|(key, value)| (key.to_ascii_lowercase(), value))
            .collect()
    }))
}
