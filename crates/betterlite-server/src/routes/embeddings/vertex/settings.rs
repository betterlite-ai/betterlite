use std::collections::BTreeMap;

use betterlite_config::sections::deployment_request_params::Raw as RawDefaults;
use betterlite_config::sections::{Section as _, azure_credentials, bedrock_settings};
use betterlite_config::types::ModelDeployment;
use betterlite_models::model_registration::JsonObject;

use super::{Configured, Credentials, RowError, RowSource, Settings};

pub(super) fn catalog(
    entry: &ModelDeployment,
    params: &JsonObject,
    encoded: &str,
    lookup: &BTreeMap<String, String>,
) -> Result<Settings, RowError> {
    // The caller can still select a mock after routing, even for a provider without a live adapter.
    let document = format!(r#"{{"model_list":[{encoded}]}}"#);
    let aws = serde_json::from_str::<bedrock_settings::Raw>(&document)?.convert(lookup)?;
    let mut azure = serde_json::from_str::<azure_credentials::Raw>(&document)?.convert(lookup)?;
    let (raw, _) = RawDefaults::parse(&document)?;
    let mut converted = raw.convert(lookup)?;
    let base = entry.litellm_params.api_base.clone();
    let credentials = Credentials::at(0, &aws, &azure, base).unwrap_or_default();
    let row = RowSource {
        params: converted.deployments.pop().unwrap_or_default(),
        api_version: entry.litellm_params.api_version.clone(),
        token: azure.deployments.pop().and_then(|auth| auth.azure_ad_token),
        client: RowSource::client_options(params),
    };
    Ok(Settings {
        verify: entry.litellm_params.ssl_verify,
        configured: Configured::from(&entry.litellm_params),
        mock: serde_json::from_slice(&serde_json::to_vec(&params.get("mock_response"))?)?,
        credentials,
        defaults: converted.embeddings.pop().unwrap_or_default(),
        row,
    })
}
