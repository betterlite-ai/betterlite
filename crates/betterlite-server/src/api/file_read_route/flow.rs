use std::mem;

use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_provider_read::target::ReadAnswer;
use betterlite_core::api::file_read_route::{
    FileMetadata, FilePageBody, ListedResponse, ProviderHints, ProviderSelection, select_provider,
};
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::validate_managed_id;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use http::request::Parts;
use serde::Serialize;

use super::errors;
use super::ports::{FileReadFailure, FileReadState, Operation, ReadKey};
use super::request::Query;
use crate::api::fine_tuning_reply;
use crate::api::provider_hints::provider_from_headers;
use crate::api::request_payload::{RequestJson, request_json};
use crate::auth::body_buffering::{BufferError, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCallInput, PreCallOutput};

const CALL_ID: &str = "litellm_call_id";

// The two ways the step can stop a flow: a response it already built, or a refusal to report
pub(super) enum Failure {
    Response(Box<Response>),
    Refused(FileReadFailure),
}

pub(super) struct Caller<'call> {
    pub(super) principal: &'call Principal,
    pub(super) auth: &'call UserAPIKeyAuth,
}

// What the handler knows about the request before the flow runs
pub(super) struct Start<'flow, Catalog, Grants> {
    pub(super) state: &'flow FileReadState<Catalog, Grants>,
    pub(super) caller: &'flow Caller<'flow>,
    pub(super) key: ReadKey,
    pub(super) parts: &'flow Parts,
    pub(super) body: Body,
}

pub(super) struct Flow<'flow, Catalog, Grants> {
    pub(super) state: &'flow FileReadState<Catalog, Grants>,
    pub(super) principal: &'flow Principal,
    pub(super) auth: &'flow UserAPIKeyAuth,
    pub(super) key: ReadKey,
    pub(super) parts: &'flow Parts,
    pub(super) operation: Operation,
    pub(super) data: JsonMap,
    pub(super) hidden: JsonMap,
}

impl<Catalog, Grants> Flow<'_, Catalog, Grants> {
    pub(super) async fn pre_call(&mut self, route_type: RouteType) -> Result<(), Failure> {
        let input = PreCallInput {
            data: mem::take(&mut self.data),
            request: self.parts,
            key: &self.key,
            route_type,
            version: Some(self.state.version.as_str()),
            model: None,
            skip_guardrails: false,
        };
        match self.state.pre_call.pre_call(input).await {
            Ok(PreCallOutput { data, .. }) => {
                self.data = data;
                Ok(())
            }
            Err(error) => {
                self.data = error.data;
                Err(Failure::Refused(refused_pre_call(error.failure)))
            }
        }
    }

    pub(super) async fn validate_managed(&self, file_id: &str) -> Result<(), Failure> {
        let checked = validate_managed_id(
            self.state.require_managed_files,
            Some(file_id),
            ResourceKind::File,
            self.state.managed_files.as_deref(),
            self.principal,
        )
        .await;
        checked.map_err(|error| Failure::Refused(errors::managed(error)))
    }

    // common_processing_pre_call_logic parses the request body into data before pre_call runs
    pub(super) async fn absorb(&mut self, incoming: Body) -> Result<(), Failure> {
        let limit = self.state.limits.max_json_bytes;
        let bytes = match read_body(incoming, limit).await {
            Ok(bytes) => bytes,
            Err(BufferError::TooLarge { observed }) => {
                return Err(Failure::Response(Box::new(body_too_large_response(
                    observed, limit,
                ))));
            }
            Err(BufferError::Unreadable(_reason)) => {
                return Err(Failure::Response(Box::new(unreadable_body_response())));
            }
        };
        match request_json(
            self.parts,
            &bytes,
            &self.state.request_body,
            &self.state.limits,
        ) {
            Ok(RequestJson::Object(object)) => {
                for (name, value) in object {
                    self.data.insert(name, value);
                }
                Ok(())
            }
            Ok(RequestJson::NonObject(_kind)) => Ok(()),
            Err(response) => Err(Failure::Response(Box::new(response))),
        }
    }

    // The route's provider chain: path (or its query alias), header, query, body, then the fallback
    pub(super) fn provider(
        &self,
        provider_path: Option<&str>,
        query: &Query,
        fallback: Option<&str>,
    ) -> Result<Option<String>, Failure> {
        let header = provider_from_headers(&self.parts.headers);
        let hints = ProviderHints {
            path: provider_path.or(query.provider.as_deref()),
            header: header.as_deref(),
            query: query.custom_llm_provider.as_deref(),
            body: self.data.get("custom_llm_provider"),
        };
        match select_provider(hints, fallback) {
            ProviderSelection::Named(name) => Ok(Some(name)),
            ProviderSelection::Missing => Ok(None),
            ProviderSelection::NotText(value) => Err(Failure::Refused(invalid_provider(&value))),
        }
    }

    pub(super) fn call_id(&self) -> String {
        self.data
            .get(CALL_ID)
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    pub(super) fn success_headers(&self) -> Result<HeaderMap, Failure> {
        fine_tuning_reply::success_headers(
            self.state.version.as_str(),
            self.state.detailed_timing,
            self.auth,
            &self.hidden,
        )
        .map_err(|error| Failure::Refused(FileReadFailure::Raised(error.to_string())))
    }

    // The success path both decorated functions share: status enqueue, custom headers, JSON body.
    pub(super) fn finish<Payload: Serialize>(&self, body: &Payload) -> Result<Response, Failure> {
        let encoded = serde_json::to_vec(body)
            .map_err(|error| Failure::Refused(FileReadFailure::Raised(error.to_string())))?;
        let mut response = Response::new(Body::from(encoded));
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let headers = self.success_headers()?;
        response.headers_mut().extend(headers);
        self.state.hooks.success_status(&self.call_id());
        Ok(response)
    }
}

pub(super) fn initial_data(file_id: &str) -> JsonMap {
    let mut data = JsonMap::new();
    data.insert(
        String::from("file_id"),
        JsonValue::String(file_id.to_owned()),
    );
    data
}

fn invalid_provider(value: &JsonValue) -> FileReadFailure {
    FileReadFailure::Raised(format!(
        "{} is not a valid LlmProviders",
        serde_json::to_string(value).unwrap_or_default()
    ))
}

pub(super) fn refused_pre_call(failure: PreCallFailure) -> FileReadFailure {
    match failure {
        PreCallFailure::Proxy(exception) => FileReadFailure::Proxy(exception),
        PreCallFailure::RateLimited(limited) => {
            FileReadFailure::Proxy(Box::new(errors::rate_limited_exception(&limited)))
        }
        PreCallFailure::Http { status, detail } => FileReadFailure::Http {
            status,
            detail: detail
                .as_str()
                .map_or_else(|| detail.to_string(), str::to_owned),
        },
    }
}

// The provider a routed credential dict names; a missing key is Python's KeyError, whose 500 keeps its repr
pub(super) fn credentials_provider(credentials: &JsonObject) -> Result<String, FileReadFailure> {
    match credentials.get("custom_llm_provider") {
        Some(Json::Text(name)) => Ok(name.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => Err(FileReadFailure::Raised(String::from(
            "'custom_llm_provider'",
        ))),
    }
}

// What afile_retrieve or afile_list answered, in the wire shape FastAPI serializes
pub(super) fn listed_response(answer: &ReadAnswer) -> ListedResponse {
    match answer {
        ReadAnswer::File(file) => ListedResponse::File(FileMetadata::from(file.as_ref())),
        ReadAnswer::Listing(listing) => ListedResponse::Page(FilePageBody::from(listing.clone())),
    }
}

pub(super) fn routed_debug(operation: Operation, model: &str, original_file_id: Option<&str>) {
    match operation {
        Operation::Retrieve => {
            let original = original_file_id.filter(|original| !original.is_empty());
            match original {
                Some(original) => tracing::debug!(
                    "Retrieved file using model: {}, original_id: {}",
                    model,
                    original
                ),
                None => tracing::debug!("Retrieved file using model: {}", model),
            }
        }
        Operation::List => tracing::debug!("Listed files using model: {}", model),
    }
}

// The two catches share the failure hook, the two log lines and the envelope
pub(super) async fn fail<Catalog, Grants>(
    flow: &Flow<'_, Catalog, Grants>,
    error: FileReadFailure,
) -> Response {
    flow.state.hooks.failure(&flow.data, &error).await;
    let message = failure_message(&error);
    tracing::error!(
        "litellm.proxy.proxy_server.{}(): Exception occured - {}",
        flow.operation.function(),
        message
    );
    tracing::debug!("{:?}", error);
    fine_tuning_reply::exception_response(&errors::exception(&error, flow.operation))
}

pub(super) async fn refuse<Catalog, Grants>(
    flow: &Flow<'_, Catalog, Grants>,
    failure: Failure,
) -> Response {
    match failure {
        Failure::Response(response) => *response,
        Failure::Refused(error) => fail(flow, error).await,
    }
}

fn failure_message(error: &FileReadFailure) -> String {
    match error {
        FileReadFailure::Http { detail, .. } => detail.clone(),
        FileReadFailure::Proxy(exception) => exception.message.clone(),
        FileReadFailure::Raised(message) => message.clone(),
        FileReadFailure::Status(status) => status.message.clone(),
    }
}

// get_team_provider_credentials expands wildcard model names against the provider catalogue, which this build has no port for
pub(super) struct TeamContext {
    credentials: CredentialSnapshot,
    providers: NoProviders,
}

impl TeamContext {
    pub(super) fn new() -> Self {
        Self {
            credentials: CredentialSnapshot::new(Vec::new()),
            providers: NoProviders,
        }
    }

    pub(super) fn get(&self) -> ExpansionContext<'_> {
        ExpansionContext {
            providers: &self.providers,
            credentials: &self.credentials,
            deployments: None,
        }
    }
}

impl Default for TeamContext {
    fn default() -> Self {
        Self::new()
    }
}

struct NoProviders;

impl ProviderModels for NoProviders {
    fn valid_models(
        &self,
        _provider: Option<&str>,
        _parameters: Option<&ModelParameters>,
    ) -> Option<Vec<String>> {
        None
    }
}
