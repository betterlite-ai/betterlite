use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_core::api::rerank_provider_plan::dispatch::{
    Headers, Params, SendRequest, provider_failure, value_failure,
};
use betterlite_error::dispatch::RawException;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::watsonx_auth::WatsonxAuth;
use betterlite_openai::watsonx_auth::environment::WatsonxEnvironment;
use betterlite_openai::watsonx_auth::error::WatsonxError;
use betterlite_openai::watsonx_auth::live_reads::{
    AuthNames, CredentialReads, api_param_names, auth_names, credential_names,
};
use betterlite_openai::watsonx_auth::transport::WatsonxTransport;
use betterlite_openai::watsonx_auth::types::WatsonxParams;
use betterlite_redact::secret::Redactor;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use crate::api::rerank_contracts::{
    BaseRerankConfig, EnvironmentRequest, MapCohereRerankParams, OptionalRerankParams,
    RerankProviderResponse, ResponseTransform,
};
use crate::api::rerank_operations::choice::map_with;
use crate::api::rerank_operations::send::send_via;
use crate::enterprise_ml_dispatch::watsonx::rerank_config;
use crate::watsonx_rerank::WatsonxRerankConfig;
use crate::watsonx_rerank::error::WatsonxRerankError;
use crate::watsonx_rerank::params::map_cohere_rerank_params;
use crate::watsonx_rerank::request::transform_rerank_request;

// the header validate_environment returns early on, as watsonx_rerank.rs spells it
const AUTHORIZATION: &str = "Authorization";
const SUPPORTED_RERANK_PARAMS: [&str; 5] = [
    "query",
    "documents",
    "top_n",
    "return_documents",
    "max_tokens_per_doc",
];

// LiteLLM's watsonx param mapping reads no name, so the auth here holds an empty environment
pub fn map_options(
    client: ProxiedClient,
    params: OptionalRerankParams<'_>,
    model: &str,
    provider: &str,
) -> Result<Params, Box<RawException>> {
    let auth = authenticate(&BTreeMap::new(), client, model, provider)?;
    let config = RouteConfig {
        proxy: rerank_config(&auth),
        headers: Headers::new(),
        url: String::new(),
        body: Params::new(),
    };
    map_with(&config, params, model, provider)
}

// The request runs through WatsonxRerankConfig before send_via builds the HTTP exchange.
pub async fn send(
    secrets: &LiveSecrets,
    client: &ProxiedClient,
    redactor: &Redactor,
    request: SendRequest<'_>,
    logging: &mut LoggingState,
) -> Result<RerankResponse, Box<RawException>> {
    let mut options = request.optional_params.clone();
    let (auth, resolved_headers) = prepare(secrets, client, &request, &mut options).await?;
    let proxy = rerank_config(&auth);
    let url = proxy
        .get_complete_url(request.api_base, Some(&options))
        .map_err(|error| failure(&error, request.model, request.provider))?;
    let body = transform_rerank_request(request.model, &options, &auth.environment)
        .map_err(|error| failure(&error, request.model, request.provider))?;
    let config = RouteConfig {
        proxy,
        headers: resolved_headers.clone(),
        url,
        body,
    };
    let forwarded = SendRequest {
        config: request.config,
        provider: request.provider,
        model: request.model,
        query: request.query,
        documents: request.documents,
        optional_params: &options,
        litellm_params: request.litellm_params,
        generic_params: request.generic_params,
        api_key: request.api_key,
        api_base: request.api_base,
        headers: &resolved_headers,
        timeout_seconds: request.timeout_seconds,
        is_async: request.is_async,
        top_n: request.top_n,
        rank_fields: request.rank_fields,
        return_documents: request.return_documents,
        max_chunks_per_doc: request.max_chunks_per_doc,
        max_tokens_per_doc: request.max_tokens_per_doc,
        instruction: request.instruction,
    };
    send_via(&config, forwarded, logging, client, redactor).await
}

// LiteLLM's rerank handler builds the headers before the URL and the body, so their names are read after the headers
async fn prepare(
    secrets: &LiveSecrets,
    client: &ProxiedClient,
    request: &SendRequest<'_>,
    options: &mut Params,
) -> Result<(WatsonxAuth<ProxiedClient>, Headers), Box<RawException>> {
    let params: WatsonxParams = serde_json::to_value(&*options)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            let converted = WatsonxRerankError::Json(error);
            failure(&converted, request.model, request.provider)
        })?;
    let mut answers = BTreeMap::new();
    let mut auth = authenticated(secrets, client, request, &params, &mut answers).await?;
    let headers = rerank_config(&auth)
        .validate_environment(request.headers.clone(), request.api_key, options)
        .await
        .map_err(|error| failure(&error, request.model, request.provider))?;
    request_names(request.api_base, &params, secrets, &mut answers)
        .await
        .map_err(|error| {
            let message = error.to_string();
            Box::new(value_failure(&message, request.model, request.provider))
        })?;
    auth.environment = WatsonxEnvironment::from_lookup(&answers);
    Ok((auth, headers))
}

// validate_environment's names are read first, and the auth that answers them is built over what they answered
async fn authenticated(
    secrets: &LiveSecrets,
    client: &ProxiedClient,
    request: &SendRequest<'_>,
    params: &WatsonxParams,
    answers: &mut BTreeMap<String, String>,
) -> Result<WatsonxAuth<ProxiedClient>, Box<RawException>> {
    let call = AuthNames {
        authorized: request.headers.contains_key(AUTHORIZATION),
        params,
        api_key: request.api_key,
    };
    auth_names(call, secrets, answers).await.map_err(|error| {
        let message = error.to_string();
        Box::new(value_failure(&message, request.model, request.provider))
    })?;
    authenticate(answers, client.clone(), request.model, request.provider)
}

// get_complete_url reads the base chain, then transform_rerank_request's _get_api_params the project, region and space
async fn request_names(
    api_base: Option<&str>,
    params: &WatsonxParams,
    secrets: &LiveSecrets,
    answers: &mut BTreeMap<String, String>,
) -> Result<(), SecretLookupError> {
    credential_names(CredentialReads::base_only(api_base), secrets, answers).await?;
    api_param_names(params, secrets, answers).await
}

struct RouteConfig<'auth, T> {
    proxy: WatsonxRerankConfig<'auth, T>,
    headers: Headers,
    url: String,
    body: Params,
}

impl<T: WatsonxTransport + Send + Sync> BaseRerankConfig for RouteConfig<'_, T> {
    type Error = WatsonxRerankError;

    fn validate_environment(
        &self,
        _request: EnvironmentRequest<'_>,
    ) -> Result<Headers, Self::Error> {
        Ok(self.headers.clone())
    }

    fn transform_rerank_request(
        &self,
        _model: &str,
        _optional_rerank_params: &Params,
        _headers: &Headers,
        _litellm_params: Option<&Params>,
    ) -> Result<Params, Self::Error> {
        Ok(self.body.clone())
    }

    fn transform_rerank_response(
        &self,
        _model_response: RerankResponse,
        request: ResponseTransform<'_>,
    ) -> Result<RerankResponse, Self::Error> {
        let raw = RerankProviderResponse {
            status_code: request.raw_response.status_code,
            headers: request.raw_response.headers.clone(),
            body: request.raw_response.body.clone(),
        };
        self.proxy.transform_rerank_response(&raw)
    }

    fn get_complete_url(
        &self,
        _api_base: Option<&str>,
        _model: &str,
        _optional_params: Option<&Params>,
    ) -> String {
        self.url.clone()
    }

    fn supported_rerank_params(&self, _model: &str) -> Vec<String> {
        SUPPORTED_RERANK_PARAMS
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    }

    fn map_cohere_rerank_params(
        &self,
        request: MapCohereRerankParams<'_>,
    ) -> Result<Params, Self::Error> {
        map_cohere_rerank_params(&request)
    }
}

fn authenticate(
    environment: &BTreeMap<String, String>,
    client: ProxiedClient,
    model: &str,
    provider: &str,
) -> Result<WatsonxAuth<ProxiedClient>, Box<RawException>> {
    let resolved = WatsonxEnvironment::from_lookup(environment);
    WatsonxAuth::new(resolved, client, Arc::new(epoch_seconds))
        .map_err(|error| Box::new(value_failure(&error.to_string(), model, provider)))
}

fn failure(error: &WatsonxRerankError, model: &str, provider: &str) -> Box<RawException> {
    let WatsonxRerankError::Watsonx(boxed) = error else {
        return Box::new(value_failure(&error.to_string(), model, provider));
    };
    let watsonx = boxed.as_ref();
    if let WatsonxError::Api {
        status_code,
        message,
        ..
    } = watsonx
    {
        return Box::new(provider_failure(
            *status_code,
            message,
            model,
            provider,
            "WatsonxError",
        ));
    }
    if let WatsonxError::IamStatus { status, .. } = watsonx {
        return Box::new(provider_failure(
            *status,
            &watsonx.to_string(),
            model,
            provider,
            "WatsonxError",
        ));
    }
    Box::new(value_failure(&error.to_string(), model, provider))
}

// the wall clock only seeds the Watsonx token cache, whose TTL no test in this module can read
#[cfg_attr(test, mutants::skip)]
fn epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
}

mod tests;
