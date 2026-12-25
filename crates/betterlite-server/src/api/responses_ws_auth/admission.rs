use axum::extract::OriginalUri;
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_auth::key_context::model_access::ModelAccessError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::responses_ws_auth::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::responses_ws_auth::FirstError;
use betterlite_logging::python_json::dumps_object;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use bytes::Bytes;
use http::{Request, Uri, request::Parts};
use thiserror::Error;

use super::{Gateway, PATH, decode_responses_ws_auth};
use crate::auth::key_context::errors::model_exception;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use http::uri::{Authority, PathAndQuery};

#[derive(Debug, Error)]
pub(super) enum AdmissionError {
    #[error(transparent)]
    First(#[from] FirstError),
    #[error("Model access checks unavailable")]
    Unavailable,
    #[error("{}", model_exception(.0).message)]
    Access(#[from] ModelAccessError),
    #[error(transparent)]
    Common(#[from] CentralChecksError),
    #[error("{}", pre_call_message(.0))]
    PreCall(#[source] Box<PreCallError>),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Request(#[from] http::Error),
}

fn pre_call_message(error: &PreCallError) -> String {
    match &error.failure {
        PreCallFailure::Proxy(proxy) => proxy.message.clone(),
        PreCallFailure::RateLimited(rate) => rate.message.clone(),
        PreCallFailure::Http { status, detail } => format!("{status}: {detail}"),
    }
}

pub(super) struct Access {
    pub(super) master: bool,
    pub(super) custom: Option<bool>,
    pub(super) settings: Settings,
}

impl From<&Config> for Access {
    fn from(config: &Config) -> Self {
        Self {
            master: config.general_settings.master_key.is_some(),
            custom: config
                .sections
                .custom_auth
                .callable
                .as_ref()
                .map(|_name| config.sections.custom_auth.run_common_checks),
            settings: config.sections.responses_ws_auth,
        }
    }
}

impl Access {
    pub(super) const fn enabled(&self) -> bool {
        (self.master
            || self.settings.modes.enable_jwt_auth.0
            || self.settings.modes.enable_oauth2_auth.0
            || self.settings.modes.enable_oauth2_proxy_auth.0)
            && !matches!(self.custom, Some(false))
    }
}

pub(super) fn scope_path(path: Option<&str>) -> &str {
    match path {
        None | Some("") => PATH,
        Some(route) => route,
    }
}

pub(super) fn synthetic(parts: Parts, model: &Json) -> Result<Request<Bytes>, AdmissionError> {
    let uri = parts
        .extensions
        .get::<OriginalUri>()
        .map_or(&parts.uri, |original| &original.0);
    let scheme = match uri.scheme_str() {
        Some("https" | "wss") => "wss",
        _ => "ws",
    };
    let host = uri
        .authority()
        .map(Authority::as_str)
        .or_else(|| parts.headers.get("host")?.to_str().ok())
        .unwrap_or("localhost");
    let url = Uri::builder()
        .scheme(scheme)
        .authority(host)
        .path_and_query(uri.path_and_query().map_or("/", PathAndQuery::as_str))
        .build()?;
    let body = dumps_object(&JsonObject::from([("model".to_owned(), model.clone())]));
    let mut request = Request::post(PATH).body(Bytes::from(body))?;
    *request.headers_mut() = parts.headers;
    *request.extensions_mut() = parts.extensions;
    request.extensions_mut().insert(OriginalUri(url));
    Ok(request)
}

pub(super) async fn prepare(
    gateway: &Gateway,
    parts: Parts,
    key: &mut UserAPIKeyAuth,
    query: Option<String>,
    text: String,
) -> Result<PreCallOutput, AdmissionError> {
    let frame = decode_responses_ws_auth(text.as_bytes(), &gateway.limits)?;
    let supplied = query.filter(|value| !value.is_empty());
    let check = supplied.is_none() && gateway.access.enabled();
    let model = supplied
        .map(Json::Text)
        .or(frame.model)
        .ok_or(FirstError::MissingModel)?;
    let request = synthetic(parts, &model)?;
    if check {
        gateway.services.authorize(&request, key).await?;
    }
    let (head, _body) = request.into_parts();
    let value = serde_json::to_value(&model)?;
    let mut data = Object::new();
    data.insert("model".to_owned(), value.clone());
    data.insert("first_message".to_owned(), JsonValue::String(text));
    let input = PreCallInput {
        data,
        request: &head,
        key,
        route_type: RouteType::ResponsesWebsocket,
        version: Some(env!("CARGO_PKG_VERSION")),
        model: value.as_str(),
        skip_guardrails: false,
    };
    let mut output = gateway
        .pre_call
        .pre_call(input)
        .await
        .map_err(|error| AdmissionError::PreCall(Box::new(error)))?;
    let hints = serde_json::from_slice::<Object>(&serde_json::to_vec(&frame.hints)?)?;
    output.data.extend(hints);
    Ok(output)
}
