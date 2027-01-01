use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_context::core_settings::{CoreSettings, SettingsError};
use betterlite_core::search::live::{LiveSearch, asearch_live};
use betterlite_core::search::{SearchOptions, SearchRequest, SearchTransport};
use betterlite_http::proxy::pool::ClientPool;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::TracingSink;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::search::records::SearchResponse;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::Redactor;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_vertex::genai::session::logging_env;
use betterlite_websearch::call_transformation::outcome::SearchFailure;
use betterlite_websearch::execution::runner::{SearchCall, SearchRunner};
use betterlite_websearch::execution::search::unclassified;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use uuid::Uuid;

use super::error::CallbackError;

// what litellm.asearch reads besides the query, so one call becomes one SearchRequest
#[derive(Deserialize)]
struct ToolArguments {
    #[serde(default)]
    api_key: Option<SecretString>,
    #[serde(default)]
    api_base: Option<String>,
    #[serde(default)]
    timeout: Option<f64>,
    #[serde(default)]
    max_results: Option<i64>,
    #[serde(default)]
    search_domain_filter: Option<Vec<String>>,
    #[serde(default)]
    max_tokens_per_page: Option<i64>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    extra_headers: Option<Headers>,
    #[serde(flatten)]
    kwargs: IndexMap<String, Json>,
}

pub struct RunnerParts {
    pub pool: ClientPool,
    pub tls: Result<TlsPolicy, TlsPolicyError>,
    pub core: Result<CoreSettings, SettingsError>,
    pub redactor: Result<Redactor, RedactionError>,
    pub proxy: Arc<ProxyPolicy>,
    pub network_mock: bool,
    pub secrets: LiveSecrets,
    pub environment: BTreeMap<String, String>,
}

// SearchClient::send makes this call for /v1/search but needs ServerState and sits outside this task's scope, so the two can't share it yet
#[derive(Clone)]
pub struct LiveRunner {
    pub parts: Arc<RunnerParts>,
}

impl RunnerParts {
    fn transport(&self) -> Result<(SearchTransport<'_>, &Redactor), SearchFailure> {
        let redactor = self
            .redactor
            .as_ref()
            .map_err(|error| unclassified(error.to_string()))?;
        let tls = self
            .tls
            .as_ref()
            .map_err(|error| unclassified(error.to_string()))?;
        let core = self
            .core
            .as_ref()
            .map_err(|error| unclassified(error.to_string()))?;
        let transport = SearchTransport {
            pool: &self.pool,
            tls,
            proxy: &self.proxy,
            core,
            network_mock: self.network_mock,
        };
        Ok((transport, redactor))
    }
}

impl SearchRunner for LiveRunner {
    async fn search(&self, call: SearchCall<'_>) -> Result<SearchResponse, SearchFailure> {
        let parts = &*self.parts;
        let request = search_request(&call).map_err(|error| unclassified(error.to_string()))?;
        let (transport, redactor) = parts.transport()?;
        let call_id = Uuid::new_v4().to_string();
        let mut state = logging_state(
            redactor,
            "asearch",
            &request.search_provider,
            &call_id,
            &request.kwargs,
        )
        .map_err(|error| unclassified(error.to_string()))?;
        let env = logging_env(redactor, &TracingSink);
        let mut log = LogContext {
            state: &mut state,
            env: &env,
        };
        let live = LiveSearch {
            secrets: &parts.secrets,
            environment: &parts.environment,
            transport,
        };
        Box::pin(asearch_live(&request, &live, &mut log))
            .await
            .map_err(|failure| SearchFailure {
                message: failure.error.to_string(),
                class: failure.class,
            })
    }
}

pub(super) fn search_request(call: &SearchCall<'_>) -> Result<SearchRequest, CallbackError> {
    let encoded = serde_json::to_string(call.params)?;
    // a decoder message can quote the tool's api_key, so only the parameter path is reported
    let arguments: ToolArguments =
        serde_path_to_error::deserialize(&mut serde_json::Deserializer::from_str(&encoded))
            .map_err(|error| CallbackError::Parameter {
                path: error.path().to_string(),
            })?;
    let timeout = arguments
        .timeout
        .map(Duration::try_from_secs_f64)
        .transpose()?;
    let mut kwargs = arguments.kwargs;
    if let Some(metadata) = call.metadata {
        let text = serde_json::to_string(metadata)?;
        kwargs.insert("litellm_metadata".to_owned(), serde_json::from_str(&text)?);
    }
    let query = serde_json::to_string(&call.query)?;
    Ok(SearchRequest {
        query: serde_json::from_str(&query)?,
        search_provider: call.search_provider.to_owned(),
        options: SearchOptions {
            max_results: arguments.max_results,
            search_domain_filter: arguments.search_domain_filter,
            max_tokens_per_page: arguments.max_tokens_per_page,
            country: arguments.country,
        },
        api_key: arguments.api_key,
        api_base: arguments.api_base,
        timeout,
        extra_headers: arguments.extra_headers.unwrap_or_default(),
        kwargs,
    })
}
