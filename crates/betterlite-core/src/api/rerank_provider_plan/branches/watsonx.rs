use super::super::dispatch::{Headers, Params, provider_failure, value_failure};
use super::Credentials;
use betterlite_error::dispatch::RawException;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolvedModel;
use betterlite_openai::watsonx_auth::credentials::get_watsonx_credentials;
use betterlite_openai::watsonx_auth::environment::WatsonxEnvironment;
use betterlite_openai::watsonx_auth::error::WatsonxError;
use betterlite_openai::watsonx_auth::live_reads::{CredentialReads, credential_names};
use betterlite_openai::watsonx_auth::types::WatsonxParams;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
pub(super) struct WatsonxRequest<'request> {
    pub(super) model: &'request str,
    pub(super) provider: &'request str,
    pub(super) resolved: &'request ResolvedModel,
    pub(super) generic_params: &'request Params,
    pub(super) secrets: &'request LiveSecrets,
    pub(super) headers: Headers,
}
// get_watsonx_credentials reads the whole generic map plus the resolved key and base and keeps a token that is not None
pub(super) async fn watsonx_credentials(
    request: WatsonxRequest<'_>,
    mapped: &mut Params,
) -> Result<Credentials, Box<RawException>> {
    let mut params = WatsonxParams::new();
    for (name, value) in request.generic_params {
        if let Ok(converted) = serde_json::to_value(value) {
            params.insert(name.clone(), converted);
        }
    }
    let api_key = request.resolved.api_key.as_ref();
    let api_base = request.resolved.api_base.as_deref();
    // the key and base names the chains reach are read here, at the call, and answer the sync chain below
    let mut answers = BTreeMap::new();
    let reads = CredentialReads::from_call(&params, api_key, api_base);
    credential_names(reads, request.secrets, &mut answers)
        .await
        .map_err(|error| {
            Box::new(value_failure(
                &error.to_string(),
                request.model,
                request.provider,
            ))
        })?;
    let environment = WatsonxEnvironment::from_lookup(&answers);
    let credentials = get_watsonx_credentials(&mut params, api_key, api_base, &environment)
        .map_err(|error| Box::new(watsonx_failure(&error, request.model, request.provider)))?;
    if let Some(token) = credentials.token {
        mapped.insert(
            "token".to_owned(),
            Json::Text(token.expose_secret().to_owned()),
        );
    }
    Ok(Credentials {
        api_key: Some(credentials.api_key),
        api_base: Some(credentials.api_base),
        headers: request.headers,
    })
}
fn watsonx_failure(error: &WatsonxError, model: &str, provider: &str) -> RawException {
    match error {
        WatsonxError::Api {
            status_code,
            message,
            ..
        } => provider_failure(*status_code, message, model, provider, "WatsonxError"),
        WatsonxError::IamStatus { status, .. } => {
            provider_failure(*status, &error.to_string(), model, provider, "WatsonxError")
        }
        WatsonxError::IamApiKeyRequired
        | WatsonxError::InvalidField { .. }
        | WatsonxError::InvalidHeader { .. }
        | WatsonxError::IamUrl(_)
        | WatsonxError::IamTransport(_)
        | WatsonxError::IamReply(_)
        | WatsonxError::IamReplyField { .. }
        | WatsonxError::Cache(_) => value_failure(&error.to_string(), model, provider),
    }
}
