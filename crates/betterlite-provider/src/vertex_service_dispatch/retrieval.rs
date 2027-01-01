use super::{VertexServicePrepared, native::NativeError};
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::vector_search_execution::config::{
    Params, PreparedSearch, SearchConfig, SearchQuery, SearchRequest, VectorStoreLogging,
    VectorStoreResponse,
};
use betterlite_core::api::vector_search_execution::error::{DirectFailure, SearchError};
use betterlite_core::api::vector_store_http_create_read::config::CreateReadConfig;
use betterlite_core::api::vector_store_http_create_read::error::CapabilityError;
use betterlite_core::api::vector_store_http_write::config::{WriteConfig, WriteParams};
use betterlite_core::api::vector_store_http_write::error::{
    BaseLlmException, HeaderMap, UrlFailure, header_map,
};
use betterlite_logging::python_json::dumps_object;
use betterlite_models::decisions::Json::{self, Bool, List, Null, Number, Object, Text};
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_openai::vector_stores::Headers;
use betterlite_vertex::endpoint_target::headers::set_headers;
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::token_cache::{CredentialCache, error::CredentialCacheError};
use betterlite_vertex::vertex_discovery_search::authorization as discovery_auth;
use betterlite_vertex::vertex_discovery_search::error::VertexDiscoverySearchError;
use betterlite_vertex::vertex_discovery_search::options::VertexSearchOptions;
use betterlite_vertex::vertex_discovery_search::records::{payload as hits, search as discovery};
use betterlite_vertex::vertex_rag_store::authorization as rag_auth;
use betterlite_vertex::vertex_rag_store::records::create::{
    CreateCall, transform_create_request, transform_create_response,
};
use betterlite_vertex::vertex_rag_store::records::payload::{self, Reply};
use betterlite_vertex::vertex_rag_store::records::search as rag;
use http::Response;
use std::collections::BTreeMap;
#[derive(Debug, Clone, Copy)]
pub enum Backend {
    Rag,
    Discovery,
}

// B1064 asks for headers synchronously, so resolve one deployment's token before building its per-call config.
#[derive(Clone)]
pub struct Retrieval {
    backend: Backend,
    deployment: VertexServicePrepared,
    local: LocalTimeContext,
    headers: Headers,
}
impl Retrieval {
    pub fn deployment(
        settings: &VertexSettings,
        params: &Params,
        search: bool,
    ) -> Result<VertexServicePrepared, NativeError> {
        VertexServicePrepared::configured(settings, None, &|field| {
            let Some(value) = params.get(field).filter(|_| search || field == "api_base") else {
                return Ok(None);
            };
            match value {
                Null => Ok(None),
                Text(string) if field != "custom_endpoint" => Ok(Some(string.clone())),
                Object(document)
                    if matches!(field, "vertex_credentials" | "vertex_ai_credentials") =>
                {
                    Ok(Some(dumps_object(document)))
                }
                Bool(flag) if field == "custom_endpoint" => Ok(Some(flag.to_string())),
                Bool(_) | Number(_) | List(_) | Object(_) | Text(_) => {
                    Err(NativeError::Setting(field, None))
                }
            }
        })
    }
    pub async fn authorize(
        backend: Backend,
        deployment: VertexServicePrepared,
        credentials: &CredentialCache,
        local: &LocalTimeContext,
    ) -> Result<Self, CredentialCacheError> {
        let params = deployment.params();
        let token = credentials
            .get_access_token(params.credentials, params.project)
            .await?;
        Ok(Self {
            backend,
            deployment,
            local: local.clone(),
            headers: set_headers(Some(&token.token), &BTreeMap::new()),
        })
    }
    fn authenticated(&self, mut headers: Headers) -> Headers {
        for key in self.headers.keys() {
            headers.retain(|name, _| !name.eq_ignore_ascii_case(key));
        }
        headers.extend(self.headers.clone());
        headers
    }
    pub fn corpus(&self, params: &Params) -> Result<CreateCall, UrlFailure> {
        let failed = |source| UrlFailure { source };
        self.validate_create()
            .map_err(|error| failed(Box::new(error)))?;
        let url =
            SearchConfig::complete_url(self, params).map_err(|error| failed(Box::new(error)))?;
        transform_create_request(params, &url).map_err(|error| failed(Box::new(error)))
    }
}

fn direct(error: VertexDiscoverySearchError) -> SearchError {
    if let VertexDiscoverySearchError::ParamType(field, expected) = error {
        return SearchError::Field { field, expected };
    }
    if let Some(status_code) = error.status_code() {
        return SearchError::Provider(BaseLlmException {
            message: error.to_string(),
            headers: HeaderMap::new(),
            status_code,
            status_code_is_synthesized: false,
        });
    }
    SearchError::Direct(DirectFailure(Box::new(error)))
}
impl SearchConfig for Retrieval {
    fn validate_environment(&self, headers: Headers, _: &Params) -> Result<Headers, SearchError> {
        Ok(self.authenticated(headers))
    }
    fn complete_url(&self, litellm_params: &Params) -> Result<String, SearchError> {
        let params = self.deployment.params();
        let base = self.deployment.api_base.as_deref();
        let settings = VertexSettings::default();
        match self.backend {
            Backend::Rag => rag_auth::get_complete_url(base, params, &settings)
                .map_err(|error| SearchError::Direct(DirectFailure(Box::new(error)))),
            Backend::Discovery => {
                let options = VertexSearchOptions::from_params(litellm_params).map_err(direct)?;
                discovery_auth::get_complete_url(base, params, &settings, &options).map_err(direct)
            }
        }
    }
    fn transform_search_request(
        &self,
        request: SearchRequest<'_>,
    ) -> Result<PreparedSearch, SearchError> {
        let query = match request.query {
            SearchQuery::Text(text) => rag::SearchQuery::Text(text.clone()),
            SearchQuery::Sequence(parts) => rag::SearchQuery::Texts(parts.clone()),
        };
        let details = &mut request.logging.model_call_details;
        let (url, raw) = match self.backend {
            Backend::Rag => {
                let input = rag::SearchRequest {
                    vector_store_id: request.vector_store_id,
                    query: &query,
                    optional_params: request.optional_params,
                    api_base: request.api_base,
                    params: self.deployment.params(),
                    settings: &VertexSettings::default(),
                };
                let call = rag::transform_search_request(&input, details)
                    .map_err(|error| DirectFailure(Box::new(error)))?;
                (call.url, call.body)
            }
            Backend::Discovery => {
                let input = discovery::SearchRequest {
                    query: &query,
                    optional_params: request.optional_params,
                    api_base: request.api_base,
                    extra_body: request.extra_body,
                    litellm_params: request.litellm_params,
                };
                let call = discovery::transform_search_request(&input, details).map_err(direct)?;
                (call.url, call.body)
            }
        };
        let Object(body) = raw else {
            return Err(SearchError::Field {
                field: "body",
                expected: "an object",
            });
        };
        Ok((url, body.into_iter().collect()))
    }
    fn transform_search_response(
        &self,
        response: &VectorStoreResponse,
        logging: &mut VectorStoreLogging,
    ) -> Result<VectorStoreSearchResponse, SearchError> {
        let reply = Reply {
            status: response.status_code,
            headers: &response.headers,
            body: &response.body,
        };
        let log = &logging.model_call_details;
        match self.backend {
            Backend::Rag => payload::transform_search_response(&reply, log)
                .map_err(|error| SearchError::Direct(DirectFailure(Box::new(error)))),
            Backend::Discovery => hits::transform_search_response(&reply, log).map_err(direct),
        }
    }
    fn error_class(&self, message: &str, status_code: u16, headers: HeaderMap) -> BaseLlmException {
        BaseLlmException {
            status_code,
            message: message.to_owned(),
            headers,
            status_code_is_synthesized: false,
        }
    }
}
impl CreateReadConfig for Retrieval {
    fn validate_create(&self) -> Result<(), CapabilityError> {
        match self.backend {
            Backend::Rag => Ok(()),
            Backend::Discovery => Err(CapabilityError {
                message: "Discovery Engine supports search only".to_owned(),
            }),
        }
    }
    fn provider(&self) -> &dyn WriteConfig {
        self
    }
}
impl WriteConfig for Retrieval {
    fn validate_environment(&self, headers: Headers, _params: &WriteParams) -> Headers {
        self.authenticated(headers)
    }
    fn complete_url(&self, _params: &WriteParams) -> Result<String, UrlFailure> {
        Ok(self.corpus(&Params::new())?.url)
    }
    fn transform_create_response(
        &self,
        response: &Response<Vec<u8>>,
    ) -> Result<Json, BaseLlmException> {
        let reply = Reply {
            status: response.status().as_u16(),
            headers: &BTreeMap::new(),
            body: response.body(),
        };
        let failure = || {
            let headers = header_map(response.headers());
            SearchConfig::error_class(self, "invalid Vertex corpus", 502, headers)
        };
        let created = transform_create_response(&reply, &self.local).map_err(|_error| failure())?;
        transcode(&created).map_err(|_error| failure())
    }
    fn error_class(&self, message: &str, status_code: u16, headers: HeaderMap) -> BaseLlmException {
        SearchConfig::error_class(self, message, status_code, headers)
    }
}
