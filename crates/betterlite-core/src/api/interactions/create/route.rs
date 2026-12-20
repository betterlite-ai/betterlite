use super::params::DEFAULT_PROVIDER;
use super::request::InteractionCreateRequest;
use betterlite_http::interactions::base::ClientError;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{
    ResolutionContext, ResolutionError, ResolutionRequest, resolve,
};
use indexmap::IndexMap;
use secrecy::SecretString;
pub(crate) struct Routed {
    pub(crate) model: Option<String>,
    pub(crate) provider: String,
}
pub(crate) enum RouteError {
    Resolution(ResolutionError),
    Client(ClientError),
}
struct Credentials {
    api_base: Option<String>,
    api_key: Option<SecretString>,
}
pub(crate) fn requested_provider(
    named: Option<&str>,
    kwargs: &IndexMap<String, Json>,
) -> Result<Option<String>, ClientError> {
    if let Some(provider) = named {
        return Ok(Some(provider.to_owned()));
    }
    optional_text(kwargs, "custom_llm_provider")
}
pub(crate) fn route(
    request: &InteractionCreateRequest<'_>,
    stripped_kwargs: &IndexMap<String, Json>,
    requested: Option<&str>,
    resolution: &ResolutionContext<'_>,
) -> Result<Routed, RouteError> {
    let credentials = routing_credentials(stripped_kwargs).map_err(RouteError::Client)?;
    let named = requested
        .filter(|provider| !provider.is_empty())
        .map(str::to_owned);
    let mut model = request.model.map(str::to_owned);
    if request.agent.is_some() && model.as_deref() == request.agent {
        model = None;
    }
    let Some(name) = model else {
        return Ok(Routed {
            model: None,
            provider: named.unwrap_or_else(|| DEFAULT_PROVIDER.to_owned()),
        });
    };
    let resolved = resolve(
        &ResolutionRequest {
            model: &name,
            custom_llm_provider: named.as_deref(),
            api_base: credentials.api_base.as_deref(),
            api_key: credentials.api_key.as_ref(),
        },
        resolution,
    )
    .map_err(RouteError::Resolution)?;
    Ok(Routed {
        model: Some(resolved.model),
        provider: resolved.provider.slug().to_owned(),
    })
}
fn routing_credentials(kwargs: &IndexMap<String, Json>) -> Result<Credentials, ClientError> {
    let api_base = optional_text(kwargs, "api_base")?;
    let api_key = optional_text(kwargs, "api_key")?.map(SecretString::from);
    Ok(Credentials { api_base, api_key })
}
fn optional_text(
    kwargs: &IndexMap<String, Json>,
    field: &'static str,
) -> Result<Option<String>, ClientError> {
    match kwargs.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(ClientError::FieldType {
                field,
                expected: "a string",
            })
        }
    }
}
