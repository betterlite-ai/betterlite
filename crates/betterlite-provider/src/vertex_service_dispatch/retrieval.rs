use std::collections::BTreeMap;

use betterlite_config::sections::vertex_credential_sources::VertexSettings;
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
use betterlite_models::decisions::Json;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_openai::vector_stores::Headers;
use betterlite_vertex::endpoint_target::headers::set_headers;
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::vertex_discovery_search::authorization as discovery_auth;
use betterlite_vertex::vertex_discovery_search::options::VertexSearchOptions;
use betterlite_vertex::vertex_discovery_search::records::{
    payload as results, search as discovery,
};
use betterlite_vertex::vertex_rag_store::authorization as rag_auth;
use betterlite_vertex::vertex_rag_store::records::create::{
    CreateCall, transform_create_request, transform_create_response,
};
use betterlite_vertex::vertex_rag_store::records::payload::{self, Reply};
use betterlite_vertex::vertex_rag_store::records::search as rag;
use http::Response;

use super::{Services, VertexServicePrepared};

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
    pub async fn authorize<Transport, Fetch>(
        backend: Backend,
        deployment: VertexServicePrepared,
        services: &Services<'_, Transport, Fetch>,
    ) -> Result<Self, CredentialCacheError> {
        let params = deployment.params();
        let token = services
            .credentials
            .get_access_token(params.credentials, params.project)
            .await?;
        Ok(Self {
            backend,
            deployment,
            local: services.local.clone(),
            headers: set_headers(Some(&token.token), &BTreeMap::new()),
        })
    }

    fn authenticated(&self, mut headers: Headers) -> Headers {
        headers.retain(|name, _value| {
            !self
                .headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case(name))
        });
        headers.extend(self.headers.clone());
        headers
    }

    pub fn corpus(&self, params: &Params) -> Result<CreateCall, UrlFailure> {
        self.validate_create().map_err(|error| UrlFailure {
            source: Box::new(error),
        })?;
        let url = SearchConfig::complete_url(self, params).map_err(|error| UrlFailure {
            source: Box::new(error),
        })?;
        transform_create_request(params, &url).map_err(|error| UrlFailure {
            source: Box::new(error),
        })
    }
}

impl SearchConfig for Retrieval {
    fn validate_environment(
        &self,
        headers: Headers,
        _params: &Params,
    ) -> Result<Headers, SearchError> {
        Ok(self.authenticated(headers))
    }

    fn complete_url(&self, fields: &Params) -> Result<String, SearchError> {
        let params = self.deployment.params();
        let base = self.deployment.api_base.as_deref();
        let settings = VertexSettings::default();
        match self.backend {
            Backend::Rag => Ok(rag_auth::get_complete_url(base, params, &settings)
                .map_err(|error| DirectFailure(Box::new(error)))?),
            Backend::Discovery => {
                let options = VertexSearchOptions::from_params(fields)
                    .map_err(|error| DirectFailure(Box::new(error)))?;
                Ok(
                    discovery_auth::get_complete_url(base, params, &settings, &options)
                        .map_err(|error| DirectFailure(Box::new(error)))?,
                )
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
                let call = discovery::transform_search_request(&input, details)
                    .map_err(|error| DirectFailure(Box::new(error)))?;
                (call.url, call.body)
            }
        };
        search_body(url, raw)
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
        let details = &logging.model_call_details;
        match self.backend {
            Backend::Rag => Ok(payload::transform_search_response(&reply, details)
                .map_err(|error| DirectFailure(Box::new(error)))?),
            Backend::Discovery => Ok(results::transform_search_response(&reply, details)
                .map_err(|error| DirectFailure(Box::new(error)))?),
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
            SearchConfig::error_class(
                self,
                "invalid Vertex corpus",
                502,
                header_map(response.headers()),
            )
        };
        let created = transform_create_response(&reply, &self.local).map_err(|_error| failure())?;
        serde_json::to_value(created)
            .and_then(serde_json::from_value)
            .map_err(|_error| failure())
    }
    fn error_class(&self, message: &str, status_code: u16, headers: HeaderMap) -> BaseLlmException {
        SearchConfig::error_class(self, message, status_code, headers)
    }
}

fn search_body(url: String, raw: Json) -> Result<PreparedSearch, SearchError> {
    let Json::Object(body) = raw else {
        return Err(SearchError::Field {
            field: "body",
            expected: "an object",
        });
    };
    Ok((url, body.into_iter().collect()))
}
