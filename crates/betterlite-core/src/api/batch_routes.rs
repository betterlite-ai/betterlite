mod tests;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;

use crate::api::batch_create_route::DEFAULT_PROVIDER;
use crate::api::batch_provider_cancel::{BatchProviderCancelInput, CancelBatchCall, CancelCall};
use crate::api::model_credentials::prepare_data_with_credentials;

pub const MODEL_CONTEXT: &str = "batch cancellation (batch created with model)";
pub const PROVIDER: &str = "custom_llm_provider";
pub const BATCH_ID: &str = "batch_id";

#[derive(Default)]
pub struct ProviderHints {
    pub path: Option<String>,
    pub header: Option<String>,
    pub query: Option<String>,
}

pub fn fallback<Apply, Check, Error>(
    data: &mut JsonObject,
    hints: ProviderHints,
    apply_team: Apply,
    check_key: Check,
) -> Result<(String, Option<SecretString>), Error>
where
    Apply: FnOnce(&mut JsonObject, &str) -> Result<Option<SecretString>, Error>,
    Check: FnOnce(Option<&SecretString>, Option<&str>) -> Result<(), Error>,
{
    let body = match data.shift_remove(PROVIDER) {
        Some(Json::Text(name)) => Some(name),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    };
    let requested = [hints.path, body, hints.header, hints.query]
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty());
    let provider = requested.as_deref().unwrap_or(DEFAULT_PROVIDER);
    data.shift_remove(BATCH_ID);
    let key = apply_team(data, provider)?;
    check_key(key.as_ref(), requested.as_deref())?;
    Ok((provider.to_owned(), key))
}

pub fn model_data(data: &mut JsonObject, credentials: &JsonObject, original: &str) {
    let _snapshot = prepare_data_with_credentials(data, credentials, Some(original), false);
    let id = data
        .shift_remove("file_id")
        .unwrap_or_else(|| Json::Text(original.to_owned()));
    data.insert(BATCH_ID.to_owned(), id);
}

// Only the SDK's own parameters cross this boundary, never the proxy's logging fields.
const PARAMS: [&str; 15] = [
    "api_base",
    "api_key",
    "api_version",
    "organization",
    "vertex_project",
    "vertex_location",
    "vertex_credentials",
    "azure_ad_token",
    "aws_region_name",
    "aws_access_key_id",
    "aws_secret_access_key",
    "aws_session_token",
    "timeout",
    "request_timeout",
    "max_retries",
];

pub fn cancel_input(
    data: &JsonObject,
    provider: &str,
    batch_id: &str,
    team_key: Option<SecretString>,
) -> Result<BatchProviderCancelInput, serde_json::Error> {
    let select = |name: &str| Some((name.to_owned(), data.get(name)?.clone()));
    let params = PARAMS.into_iter().filter_map(select).collect();
    let mut fields: JsonObject = ["extra_headers", "extra_body", "model"]
        .into_iter()
        .filter_map(select)
        .collect();
    fields.insert("provider".to_owned(), Json::Text(provider.to_owned()));
    fields.insert(BATCH_ID.to_owned(), Json::Text(batch_id.to_owned()));
    fields.insert("params".to_owned(), Json::Object(params));
    let mut call: CancelBatchCall = serde_json::from_value(serde_json::to_value(fields)?)?;
    call.params.api_key = team_key.or(call.params.api_key);
    call.call = CancelCall::Async {
        model_in_kwargs: None,
    };
    Ok(BatchProviderCancelInput::Cancel(Box::new(call)))
}
